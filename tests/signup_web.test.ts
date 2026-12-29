// A new player signs up into a browser session, with no device token, and is asked once about the daily reminder.
import assert from 'node:assert/strict';
import {test} from 'node:test';
import type {Browser} from 'playwright';
import {fulfillAsset, launch, page as built} from './support/web.ts';

async function signUp(browser: Browser, remind: boolean, saves: boolean) {
  const context = await browser.newContext({locale: 'en-US', viewport: {width: 390, height: 850}});
  const reminders: {authorization: string | undefined; csrf: string | undefined; body: unknown}[] = [];
  const signUps: {csrf: string | undefined; body: Record<string, unknown>}[] = [];
  await context.route('**/*', async route => {
    const request = route.request(), pathname = new URL(request.url()).pathname;
    if (pathname === '/login') return route.fulfill({contentType: 'text/html', body: built('login')});
    if (pathname === '/') return route.fulfill({contentType: 'text/html', body: '<h1>home</h1>'});
    if (await fulfillAsset(route, pathname)) return;
    if (pathname === '/auth/status') return route.fulfill({json: {registration: true, oauth: []}});
    if (pathname === '/api/accounts') {
      signUps.push({csrf: request.headers()['x-ankiquest-csrf'], body: request.postDataJSON()});
      return route.fulfill({status: 201, json: {user: 'alice', display: 'alice'}});
    }
    if (pathname === '/api/community/reminders/alice') {
      reminders.push({authorization: request.headers().authorization, csrf: request.headers()['x-ankiquest-csrf'], body: request.postDataJSON()});
      return saves ? route.fulfill({json: {}}) : route.fulfill({status: 500});
    }
    return route.fulfill({status: 404, body: pathname});
  });
  const page = await context.newPage();
  await page.goto('http://ankiquest.test/login?signup=1');
  await page.locator('#signup-user').fill('alice');
  await page.locator('#signup-password').fill('a long password');
  await page.locator('#signup-form button[type=submit]').click();
  await page.locator('#ready-panel').waitFor();
  assert.equal(signUps[0]!.csrf, '1', 'the website asks for a session, not a token');
  assert.equal(await page.locator('#ready-panel').textContent().then(text => /token/i.test(text ?? '')), false, 'no token is shown');
  assert.equal(await page.locator('#signup-remind').isChecked(), false, 'nothing is turned on unasked');
  assert.equal(await page.locator('#signup-remind-hour').isVisible(), false);
  if (remind) {
    await page.locator('#signup-remind').check();
    assert.equal(await page.locator('#signup-remind-hour').inputValue(), '20');
    await page.locator('#signup-remind-hour').selectOption('9');
  }
  await page.locator('#ready-continue').click();
  return {context, page, reminders, signUps};
}

test('the daily reminder is saved only when a new player asks for it', async () => {
  const browser = await launch();
  try {
    const asked = await signUp(browser, true, true);
    await asked.page.waitForURL('http://ankiquest.test/');
    assert.deepEqual(asked.reminders, [{authorization: undefined, csrf: '1', body: {gentle_daily: true, reminder_hour: 9}}]);
    await asked.context.close();

    const declined = await signUp(browser, false, true);
    await declined.page.waitForURL('http://ankiquest.test/');
    assert.deepEqual(declined.reminders, []);
    await declined.context.close();
  } finally {
    await browser.close();
  }
});

test('a reminder that cannot be saved is said once and does not block the way on', async () => {
  const browser = await launch();
  try {
    const {context, page, reminders} = await signUp(browser, true, false);
    await page.locator('#signup-remind-status:has-text("could not be saved")').waitFor();
    await page.locator('#ready-continue').click();
    await page.waitForURL('http://ankiquest.test/');
    assert.equal(reminders.length, 1);
    await context.close();
  } finally {
    await browser.close();
  }
});

test('a server with terms asks a new player to accept them', async () => {
  const browser = await launch();
  try {
    const context = await browser.newContext({locale: 'en-US', viewport: {width: 390, height: 850}});
    const created: Record<string, unknown>[] = [];
    await context.route('**/*', async route => {
      const request = route.request(), pathname = new URL(request.url()).pathname;
      if (pathname === '/login') return route.fulfill({contentType: 'text/html', body: built('login')});
      if (await fulfillAsset(route, pathname)) return;
      if (pathname === '/auth/status') return route.fulfill({json: {registration: true, oauth: [], terms: 1}});
      if (pathname === '/api/accounts') {
        created.push(request.postDataJSON());
        return route.fulfill({status: 201, json: {user: 'alice', display: 'alice'}});
      }
      return route.fulfill({status: 404, body: pathname});
    });
    const page = await context.newPage();
    await page.goto('http://ankiquest.test/login?signup=1');
    await page.locator('#signup-user').fill('alice');
    await page.locator('#signup-password').fill('a long password');
    const box = page.locator('#signup-terms'), submit = page.locator('#signup-form button[type=submit]');
    await box.waitFor();
    assert.equal(await box.isChecked(), false);
    await submit.click();
    assert.equal(await box.evaluate((field: HTMLInputElement) => field.validity.valueMissing), true);
    assert.equal(created.length, 0, 'no account without accepting');
    await box.check();
    await submit.click();
    await page.locator('#ready-panel').waitFor();
    assert.equal(created[0]!.terms, 1);
    await context.close();
  } finally {
    await browser.close();
  }
});

test('an existing player accepts the terms on their page', async () => {
  const browser = await launch();
  try {
    const context = await browser.newContext({locale: 'de-DE', viewport: {width: 390, height: 850}});
    const accepted: unknown[] = [];
    let member: {user: string} | null = null;
    await context.route('**/*', async route => {
      const request = route.request(), pathname = new URL(request.url()).pathname;
      if (pathname === '/terms') return route.fulfill({contentType: 'text/html', body: built('terms')});
      if (await fulfillAsset(route, pathname)) return;
      if (pathname === '/auth/status') {
        return route.fulfill({json: {member, terms: 1, ...(member ? {terms_accepted: accepted.length > 0} : {})}});
      }
      if (pathname === '/api/terms/alice') {
        accepted.push(request.postDataJSON());
        return route.fulfill({json: {version: 1, accepted: true}});
      }
      return route.fulfill({status: 404, body: pathname});
    });
    const page = await context.newPage();
    const button = page.locator('#terms-accept button');
    await page.goto('http://ankiquest.test/terms', {waitUntil: 'networkidle'});
    assert.equal(await button.isVisible(), false, 'nothing to accept while signed out');

    member = {user: 'alice'};
    await page.reload();
    await button.waitFor();
    assert.equal(await button.textContent(), 'Nutzungsbedingungen annehmen');
    if (process.env.TERMS_SHOT) await page.screenshot({path: process.env.TERMS_SHOT, fullPage: true});
    await button.click();
    await page.getByText('Du hast die Nutzungsbedingungen angenommen.').waitFor();
    assert.deepEqual(accepted, [{version: 1}]);
    assert.equal(await button.isVisible(), false);
    await page.reload({waitUntil: 'networkidle'});
    assert.equal(await button.isVisible(), false, 'asked once');
    await context.close();
  } finally {
    await browser.close();
  }
});
