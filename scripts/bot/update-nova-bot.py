"""Update the supplied Nova bot in place and keep a copy for rollback."""

import argparse
import ast
import shutil
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bot_file", type=Path)
    path = parser.parse_args().bot_file.resolve()
    source = path.read_text(encoding="utf-8-sig")
    old_import = "import delegate_trials"
    new_import = "import nova_scoped_trials as delegate_trials"
    if new_import not in source:
        substitutions = (
            (old_import, new_import),
            ('await catalog_tools.quota_plan(api,catalog,quote["quota"])', '0'),
            ('await catalog_tools.quota_plan(api, catalog, quote["quota"])', '0'),
        )
        for before, after in substitutions:
            if source.count(before) != 1:
                raise SystemExit("Unexpected Nova bot source. No changes were made.")
            source = source.replace(before, after)
    ast.parse(source)
    companion = Path(__file__).with_name("nova_scoped_trials.py")
    target = path.with_name(companion.name)
    backup = path.with_suffix(path.suffix + ".before-sales-api")
    if not backup.exists():
        shutil.copy2(path, backup)
    if target.resolve() != companion.resolve():
        shutil.copyfile(companion, target)
    temporary = path.with_suffix(".sales-api.tmp")
    temporary.write_text(source, encoding="utf-8")
    temporary.chmod(path.stat().st_mode)
    temporary.replace(path)
    print("Nova bot source updated. Restart the existing bot service.")


if __name__ == "__main__":
    main()
