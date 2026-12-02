import { chromium } from 'playwright';
import { execFileSync } from 'node:child_process';
import assert from 'node:assert/strict';
const browser = await chromium.launch({channel: 'chrome', headless: true});
try {
  const page = await browser.newPage();
  const base = 'http://127.0.0.1:18539/existing/owner/';
  await page.goto(base);
  async function login(p,username,password) {
    await p.locator('.login-card input[autocomplete="username"]').fill(username);
    await p.locator('input[autocomplete="current-password"]').fill(password);
    await p.locator('.login-form button[type=submit]').click();
  }
  await login(page,'owner',process.env.OWNER_PASS);
  await page.locator('.vanilla-panel aside .sidebar-nav').waitFor();
  await page.locator('.metric-grid').waitFor();
  for (const action of ['setting/apiTokens/create','inbounds/add','xray/update']) {
    assert.ok([401,403,404,302,307].includes((await page.request.post(new URL('../panel/api/'+action,base).href,{maxRedirects:0,data:{}})).status()));
  }
  await page.goto(base + 'admins');
  await page.getByText('Add admin', {exact: true}).first().waitFor();
  const add=page.getByRole('button',{name:'Add admin'});
  await add.click({timeout:8000}).catch(async e=>{
    console.log(await page.locator('.app-shell, aside.sidebar,.workspace,.workspace .content,.groups-page,.content-shell,.ant-card-head-extra').evaluateAll(nodes=>nodes.map(el=>[el.className,el.getBoundingClientRect().toJSON(),getComputedStyle(el).position,getComputedStyle(el).display,getComputedStyle(el).gridTemplateColumns])));
    throw e;
  });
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
  await page.locator('.inbounds-page .summary-card').waitFor();
  await page.getByText('Fixture VLESS',{exact:true}).waitFor();
  execFileSync('python3',['-c', "import os, sqlite3; db=sqlite3.connect(os.path.join(os.environ['XUI_DB_FOLDER'],'x-ui.db')); db.execute(\"update inbounds set up=1048576, down=2097152 where remark='Fixture VLESS'\"); db.commit()"]);
  const row = page.getByRole('row').filter({hasText:'Fixture VLESS'});
  await row.getByText(/3\.00 MB/).waitFor();
  await row.getByText(/↑.*[1-9].*B\/s.*↓.*[1-9].*B\/s/).waitFor();
  assert.equal(await page.getByRole('button',{name:/add inbound|edit inbound|delete inbound/i}).count(),0);
  const api = base+'api/';
  const csrf = (await (await page.request.get(api+'csrf-token')).json()).obj;
  for (const action of ['inbounds/add','inbounds/update/1','inbounds/del/1','setting/apiTokens/create','xray/update']) {
    assert.ok([403,404,405].includes((await page.request.post(api+action,{headers:{'X-CSRF-Token':csrf},data:{}})).status()));
  }
  assert.equal((await page.request.post(api+'clients/add',{data:{email:'bad'}})).status(),403);
  await page.goto(base+'clients');
  const clientForm = page.getByRole('form', { name: 'Add Client', exact: true });
  await clientForm.locator('input.ant-input').first().fill('owner-client-test');
  await clientForm.getByRole('combobox').first().click();
  await page.getByText('Fixture VLESS',{exact:true}).last().click();
  await page.keyboard.press('Escape');
  await clientForm.getByRole('spinbutton').fill('2');
  const saved = page.waitForResponse(r => r.url().endsWith('/api/clients/add') && r.request().method()==='POST');
  await clientForm.getByRole('button',{name:'Create',exact:true}).click();
  assert.equal((await (await saved).json()).success,true);
  const delegate = await browser.newPage();
  await delegate.goto(new URL('../admin/',base).href);
  await login(delegate,'browser-owner-test','browser-fixture-password');
  await delegate.locator('.vanilla-panel aside .sidebar-nav').waitFor();
  await delegate.locator('.delegated-dashboard .health-card .health-list').waitFor();
  assert.equal(await delegate.getByText('IP Addresses', { exact: true }).count(), 0);
  const delegateStatus = await delegate.request.get(new URL('../admin/api/server/status', base).href);
  assert.equal(delegateStatus.status(), 200);
  assert.ok((await delegateStatus.json()).obj.publicIP);
  await delegate.setViewportSize({width:390,height:844});
  await delegate.locator('.mobile-menu').click();
  await delegate.locator('dialog[open] .sidebar-nav a[href$="/inbounds"]').click();
  await delegate.locator('.inbounds-page .summary-card').waitFor();
  const master = await browser.newPage();
  await master.goto(new URL('../',base).href);
  await login(master,'fixture-master','fixture-master-password');
  await master.locator('.ant-sidebar').waitFor();
  assert.equal(await master.locator('.vanilla-panel').count(),0);
  await page.goto(base);
  await page.locator('.sidebar-account button:visible').click();
  await page.locator('.login-card').waitFor();
  assert.equal((await page.request.get(base+'api/inbounds')).status(),401);
} finally { await browser.close(); }
