import { chromium } from 'playwright';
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
} finally { await browser.close(); }
