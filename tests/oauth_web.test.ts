import assert from 'node:assert/strict';
import {test} from 'node:test';
import type {Browser} from 'playwright';
import {fulfillAsset, launch, page as built} from './support/web.ts';

async function login(browser: Browser, oauth: string[] | undefined) {
  const context = await browser.newContext({locale: 'en-US', viewport: {width: 390, height: 900}});
  await context.route('**/*', async route => {
    const pathname = new URL(route.request().url()).pathname;
    if (pathname === '/login') return route.fulfill({contentType: 'text/html', body: built('login')});
    if (await fulfillAsset(route, pathname)) return;
    if (pathname === '/auth/status') return route.fulfill({json: {private_site: false, registration: true, authenticated: false, member: null, ...(oauth ? {oauth} : {})}});
    return route.fulfill({status: 404, body: ''});
  });
  const page = await context.newPage(), errors: string[] = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.goto('http://ankiquest.test/login?next=%2Ftoday');
  await page.locator('#accounts').waitFor();
  await page.waitForTimeout(100);
  const links = await page.locator('#oauth a').evaluateAll(links => links.map(link => [link.textContent, link.getAttribute('href')]));
  const shown = await page.locator('#oauth').isVisible();
  await context.close();
  return {links, shown, errors};
}

async function settings(browser: Browser, confirmedUntil: number | null = null, linked = true, signIn?: string) {
  const context = await browser.newContext({locale: 'en-US', viewport: {width: 390, height: 1400}});
  const posted: unknown[] = [];
  await context.route('**/*', async route => {
    const request = route.request(), pathname = new URL(request.url()).pathname;
    if (pathname === '/settings') return route.fulfill({contentType: 'text/html', body: built('personal')});
    if (await fulfillAsset(route, pathname)) return;
    if (pathname === '/auth/status') return route.fulfill({json: {private_site: false, registration: true, authenticated: true, member: {user: 'ana', display: 'Ana'}, oauth: ['github', 'gitlab']}});
    if (pathname === '/api/accounts/ana') return route.fulfill({json: {user: 'ana', display: 'Ana', created_at: 0, password: false, confirmed_until: confirmedUntil}});
    if (pathname === '/api/sign-in/ana') {
      if (request.method() === 'POST') {
        const body = request.postDataJSON();
        posted.push({csrf: request.headers()['x-ankiquest-csrf'] ?? null, body});
        if (body.action === 'token') return route.fulfill({status: 201, json: {token: 'fresh-device-token'}});
      }
      return route.fulfill({json: {account: true, password: false, providers: [
        {provider: 'github', name: 'GitHub', linked: false},
        {provider: 'gitlab', name: 'GitLab', linked},
      ], ...(signIn ? {sign_in: signIn} : {})}});
    }
    return route.fulfill({status: 404, body: ''});
  });
  const page = await context.newPage(), errors: string[] = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.goto('http://ankiquest.test/settings');
  await page.locator('.sign-in-row').first().waitFor();
  const result = {
    rows: (await page.locator('.sign-in-row').allInnerTexts()).map(text => text.replace(/\s+/g, ' ')),
    link: await page.locator('.sign-in-row a').count() ? await page.locator('.sign-in-row a').getAttribute('href') : null,
    reauth: await page.locator('#delete-account-reauth [data-reauth]').evaluateAll(links => links.map(link => [link.textContent, link.getAttribute('href')])),
    passwordForm: await page.locator('#password-form').count(),
    currentField: await page.locator('#password-form input[name=current]').count(),
    unlinkDisabled: linked && await page.locator('[data-unlink=gitlab]').isDisabled(),
    reauthHints: await page.locator('.reauth .settings-hint').allInnerTexts(),
    deleteForm: await page.locator('#delete-account-form').count(),
    passwordField: await page.locator('#delete-account-form input[name=password]').count(),
    token: '',
    posted,
    wide: await page.evaluate(() => document.documentElement.scrollWidth > innerWidth),
    errors,
  };
  await page.click('#new-device-token');
  await page.locator('#device-token', {hasText: 'fresh-device-token'}).waitFor();
  result.token = (await page.locator('#device-token').textContent()) ?? '';
  await context.close();
  return result;
}

test('sign-in buttons appear only for configured providers', async () => {
  const browser = await launch();
  try {
    const configured = await login(browser, ['github', 'gitlab', 'unknown']);
    assert.equal(configured.shown, true);
    assert.deepEqual(configured.links, [
      ['Sign in with GitHub', '/auth/oauth/github?next=%2Ftoday'],
      ['Sign in with GitLab', '/auth/oauth/gitlab?next=%2Ftoday'],
    ]);
    assert.deepEqual(configured.errors, []);
    const none = await login(browser, undefined);
    assert.equal(none.shown, false);
    assert.deepEqual(none.links, []);
    assert.deepEqual(none.errors, []);
  } finally {
    await browser.close();
  }
});

test('a passwordless account that signed in again can link, set a password and delete', async () => {
  const browser = await launch();
  try {
    const page = await settings(browser, Date.now() + 600_000);
    assert.equal(page.link, '/auth/oauth/github?link=1');
    assert.deepEqual(page.reauth, []);
    assert.equal(page.deleteForm, 1);
    assert.equal(page.passwordForm, 1);
    assert.equal(page.passwordField, 0, 'no username or password to type');
    assert.deepEqual(page.errors, []);
  } finally {
    await browser.close();
  }
});

test('an account without a password or a linked sign-in is told who can give it a password', async () => {
  const browser = await launch();
  try {
    const page = await settings(browser, null, false);
    assert.deepEqual(page.rows, ['GitHub Link', 'GitLab Link']);
    assert.equal(page.link, null, 'a device alone adds no way in');
    assert.equal(page.passwordForm, 0);
    assert.deepEqual(page.reauth, []);
    const operator = 'Ask the person who runs your server to set a first password for you; you can change it here afterwards.';
    assert.deepEqual(page.reauthHints, [operator, operator], 'in the sign-in card and the delete section, with no empty sign-in-again buttons');
    assert.deepEqual(page.errors, []);
  } finally {
    await browser.close();
  }
});

test('a player who signs in only with a token sets a first password with it', async () => {
  const browser = await launch();
  try {
    const page = await settings(browser, null, false, 'token_only');
    assert.equal(page.passwordForm, 1);
    assert.equal(page.currentField, 0, 'there is no current password');
    assert.deepEqual(page.errors, []);
  } finally {
    await browser.close();
  }
});

test('settings link providers, keep the last sign-in and make device tokens', async () => {
  const browser = await launch();
  try {
    const page = await settings(browser);
    assert.deepEqual(page.rows, ['GitHub Link', 'GitLab Unlink']);
    assert.equal(page.link, null, 'linking waits until the player signs in again');
    assert.equal(page.unlinkDisabled, true, 'the only way in cannot be unlinked');
    assert.equal(page.deleteForm, 0, 'an account without a password signs in again before deleting');
    assert.equal(page.passwordForm, 0);
    assert.deepEqual(page.reauth, [['Sign in again with GitLab', '/auth/oauth/gitlab?reauth=1']]);
    assert.equal(page.passwordField, 0);
    assert.equal(page.token, 'fresh-device-token');
    assert.deepEqual(page.posted, [{csrf: '1', body: {action: 'token'}}]);
    assert.equal(page.wide, false);
    assert.deepEqual(page.errors, []);
  } finally {
    await browser.close();
  }
});

async function passwordAndDevices(browser: Browser) {
  const context = await browser.newContext({locale: 'en-US', viewport: {width: 390, height: 1400}});
  const posted: unknown[] = [];
  let devices = [
    {id: 'aaaaaaaaaaaaaaaa', kind: 'web', name: null, created_at: 1790000000000, current: true},
    {id: 'bbbbbbbbbbbbbbbb', kind: 'app', name: 'AnkiDroid (Pixel)', created_at: 1780000000000, last_used_at: 1790000000000, current: false},
    {id: 'cccccccccccccccc', kind: 'app', name: 'Anki desktop (Linux)', created_at: 1770000000000, current: false},
  ];
  await context.route('**/*', async route => {
    const request = route.request(), pathname = new URL(request.url()).pathname;
    if (pathname === '/settings') return route.fulfill({contentType: 'text/html', body: built('personal')});
    if (await fulfillAsset(route, pathname)) return;
    if (pathname === '/auth/status') return route.fulfill({json: {private_site: false, registration: true, authenticated: true, member: {user: 'ana', display: 'Ana'}}});
    if (pathname === '/api/accounts/ana') return route.fulfill({json: {user: 'ana', display: 'Ana', created_at: 0, password: true}});
    if (pathname === '/api/display-name/ana') {
      assert.equal(request.method(), 'POST');
      assert.equal(request.headers()['x-ankiquest-csrf'], '1');
      assert.deepEqual(request.postDataJSON(), {display: '  Ana María  '});
      return route.fulfill({json: {display: 'Ana María'}});
    }
    if (pathname === '/api/sign-in/ana') {
      if (request.method() === 'POST') {
        const body = request.postDataJSON();
        posted.push({csrf: request.headers()['x-ankiquest-csrf'] ?? null, body});
        if (body.current !== 'old long password') return route.fulfill({status: 403, json: {error: 'That password is not right.'}});
      }
      return route.fulfill({json: {account: true, password: true, providers: []}});
    }
    if (pathname === '/api/devices/ana') {
      if (request.method() === 'POST') {
        const body = request.postDataJSON();
        posted.push({csrf: request.headers()['x-ankiquest-csrf'] ?? null, body});
        devices = devices.filter(device => body.action === 'sign_out' ? device.id !== body.id : device.current);
      }
      return route.fulfill({json: {devices}});
    }
    return route.fulfill({status: 404, body: ''});
  });
  const page = await context.newPage(), errors: string[] = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.goto('http://ankiquest.test/settings');
  await page.locator('#password-form').waitFor();
  const display = page.locator('#display-form input');
  assert.equal(await display.inputValue(), 'Ana');
  await display.fill('  Ana María  ');
  await page.locator('#display-form button').click();
  await page.locator('#display-form .status', {hasText: 'Saved.'}).waitFor();
  assert.equal(await display.inputValue(), 'Ana María');
  const rows = (await page.locator('.device-row').allInnerTexts()).map(text => text.replace(/\s+/g, ' '));
  const wide = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth);
  const rename = page.locator('#username-form');
  assert.equal(await rename.locator('[name=user]').inputValue(), 'ana');
  await page.route('**/api/username/ana', async route => {
    assert.deepEqual(route.request().postDataJSON(), {user: 'taken', password: 'test password'});
    await route.fulfill({status: 409, json: {error: 'That username is taken.'}});
  });
  page.once('dialog', dialog => dialog.accept());
  await rename.locator('[name=user]').fill('taken');
  await rename.locator('[name=password]').fill('test password');
  await rename.locator('button').click();
  await rename.locator('.status.error').waitFor();
  assert.equal(await rename.locator('.status').textContent(), 'That username is taken.');
  assert.equal(await rename.locator('[name=password]').inputValue(), '');
  await page.fill('#password-form input[name=current]', 'wrong long password');
  await page.fill('#password-form input[name=password]', 'a new long password');
  await page.click('#password-form button[type=submit]');
  await page.locator('#password-form .status.error').waitFor();
  const refused = await page.locator('#password-form .status').textContent();
  await page.fill('#password-form input[name=current]', 'old long password');
  await page.click('#password-form button[type=submit]');
  await page.locator('#password-form .status', {hasText: 'Password changed.'}).waitFor();
  await page.click('[data-sign-out=bbbbbbbbbbbbbbbb]');
  const armed = await page.locator('[data-sign-out=bbbbbbbbbbbbbbbb]').textContent();
  await page.click('[data-sign-out=bbbbbbbbbbbbbbbb]');
  await page.locator('#devices-status', {hasText: 'Signed out.'}).waitFor();
  const afterOne = await page.locator('.device-row').count();
  await page.click('#sign-out-others');
  await page.click('#sign-out-others');
  await page.locator('#devices-status', {hasText: 'Your other devices were signed out.'}).waitFor();
  const afterAll = await page.locator('.device-row').count();
  const othersButton = await page.locator('#sign-out-others').count();
  await context.close();
  return {rows, wide, refused, armed, afterOne, afterAll, othersButton, posted, errors};
}

test('settings change the password and sign devices out', async () => {
  const browser = await launch();
  try {
    const page = await passwordAndDevices(browser);
    assert.equal(page.rows.length, 3);
    assert.match(page.rows[0]!, /^Web browser Signed in .+ This device$/);
    assert.match(page.rows[1]!, /^AnkiDroid \(Pixel\) Signed in .+ Last used .+ Sign out$/);
    assert.doesNotMatch(page.rows[2]!, /Last used/, 'a token not used since this was recorded shows only when it signed in');
    assert.equal(page.wide, false);
    assert.equal(page.refused, 'That password is not right.');
    assert.equal(page.armed, 'Tap again to confirm');
    assert.equal(page.afterOne, 2);
    assert.equal(page.afterAll, 1);
    assert.equal(page.othersButton, 0);
    assert.deepEqual(page.posted, [
      {csrf: '1', body: {action: 'password', password: 'a new long password', sign_out_others: false, current: 'wrong long password'}},
      {csrf: '1', body: {action: 'password', password: 'a new long password', sign_out_others: false, current: 'old long password'}},
      {csrf: '1', body: {action: 'sign_out', id: 'bbbbbbbbbbbbbbbb'}},
      {csrf: '1', body: {action: 'sign_out_others'}},
    ]);
    assert.deepEqual(page.errors, []);
  } finally {
    await browser.close();
  }
});
