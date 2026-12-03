"""Bridge Nova's trial button to the scoped Sanaei sales API."""

import json
import os
import sqlite3
import urllib.request
import uuid
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit


class TrialEnded(RuntimeError):
    pass


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def open_ledger(data_dir):
    connection = sqlite3.connect(Path(data_dir) / "sanaei-trials.sqlite3")
    connection.execute("""
        CREATE TABLE IF NOT EXISTS trials (
            user_id INTEGER PRIMARY KEY,
            reference TEXT NOT NULL,
            issued INTEGER NOT NULL DEFAULT 0
        )
    """)
    return connection


def request_trial(reference):
    root = os.environ.get("SANAEI_URL", "").rstrip("/")
    token = os.environ.get("SANAEI_SALES_TOKEN", "")
    base = urlsplit(root)
    if (base.scheme != "https" or not base.hostname or base.username or base.password
            or base.query or base.fragment or len(token) < 32):
        raise ValueError("Set the HTTPS Sanaei panel URL and scoped sales token.")
    request = urllib.request.Request(
        root + "/delegate-sales/v1/trials",
        data=json.dumps({"reference": reference}).encode(),
        headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
    )
    with urllib.request.build_opener(NoRedirect()).open(request, timeout=30) as response:
        payload = json.load(response)
    if payload.get("success") is not True:
        raise ValueError("Sanaei could not issue a trial.")
    uri = payload["obj"]["subscriptionUrl"]
    if urlsplit(uri).scheme not in {"https", "http"} or not urlsplit(uri).hostname:
        raise ValueError("Sanaei returned an invalid subscription URL.")
    return uri


def issue(data_dir, uid):
    with closing(open_ledger(data_dir)) as db:
        with db:
            db.execute("INSERT OR IGNORE INTO trials(user_id, reference) VALUES (?, ?)",
                       (uid, "nova-" + uuid.uuid4().hex))
            reference, issued = db.execute(
                "SELECT reference, issued FROM trials WHERE user_id = ?", (uid,)
            ).fetchone()
        if issued:
            raise TrialEnded()
        uri = request_trial(reference)
        with db:
            changed = db.execute(
                "UPDATE trials SET issued = 1 WHERE user_id = ? AND reference = ? AND issued = 0",
                (uid, reference),
            )
            if changed.rowcount != 1:
                raise TrialEnded()
        return uri


def reset_all(data_dir):
    with closing(open_ledger(data_dir)) as db, db:
        return db.execute("DELETE FROM trials WHERE issued = 1").rowcount
