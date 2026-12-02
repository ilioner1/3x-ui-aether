import { chromium } from 'playwright';
import { execFileSync } from 'node:child_process';
import assert from 'node:assert/strict';
const browser = await chromium.launch({channel: 'chrome', headless: true});
try {
  const page = await browser.newPage({httpCredentials: {username: 'owner', password: process.env.OWNER_PASS}});
  const base = 'http://127.0.0.1:18539/existing/owner/';
  await page.goto(base);
  await page.locator('.ant-sidebar').waitFor();
  await page.locator('.panel-topbar').waitFor();
  await page.goto(base + 'admins');
  await page.getByText('Add admin', {exact: true}).first().waitFor();
  await page.getByRole('button',{name:'Add admin'}).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Username').fill('browser-owner-test');
  await dialog.getByLabel('Password').fill('browser-fixture-password');
  await dialog.getByRole('combobox').click();
  await page.getByText('Fixture group', {exact:true}).last().click();
  await dialog.getByRole('button',{name:'Save'}).click();
  await page.getByText('browser-owner-test',{exact:true}).first().waitFor();
  assert.equal(await page.getByText('Add group', {exact: true}).count(), 0);
  assert.equal((await page.request.get(base+'delegated-admins/data')).status(), 200);
  await page.goto(base+'admins-reports');
  await page.getByText('Admin Reports', {exact:true}).first().waitFor();
  await page.goto(base+'inbounds');
  await page.getByText('Fixture VLESS',{exact:true}).waitFor();
  execFileSync('python3',['-c', "import os, sqlite3; db=sqlite3.connect(os.path.join(os.environ['XUI_DB_FOLDER'],'x-ui.db')); db.execute(\"update inbounds set up=1048576, down=2097152 where remark='Fixture VLESS'\"); db.commit()"]);
  const row = page.getByRole('row').filter({hasText:'Fixture VLESS'});
  await row.getByText('3.00 MB',{exact:true}).waitFor();
  await row.getByText(/↑.*[1-9].*B\/s.*↓.*[1-9].*B\/s/).waitFor();
  assert.equal(await page.getByRole('button',{name:/add inbound|edit inbound|delete inbound/i}).count(),0);
  const api = base+'api/';
  const csrf = (await (await page.request.get(api+'csrf-token')).json()).obj;
  for (const action of ['inbounds/add','inbounds/update/1','inbounds/del/1','setting/apiTokens/create','xray/update']) {
    assert.ok([403,404,405].includes((await page.request.post(api+action,{headers:{'X-CSRF-Token':csrf},data:{}})).status()));
  }
  assert.equal((await page.request.post(api+'clients/add',{data:{email:'bad'}})).status(),403);
  await page.goto(base+'clients');
  await page.getByLabel('Client name').fill('owner-client-test');
  await page.getByRole('combobox').click();
  await page.getByText('Fixture VLESS (vless:31842)',{exact:true}).last().click();
  await page.keyboard.press('Escape');
  await page.getByLabel('Quota (GiB)').fill('2');
  await page.getByRole('button',{name:'Create client'}).click();
  await page.getByText('Client created · owner-client-test',{exact:true}).waitFor();
} finally { await browser.close(); }
