// Browser checks for the friends page, invite links and the leaderboard scope picker.
import assert from 'node:assert/strict';
import {test} from 'node:test';
import type {Browser, BrowserContext, Page} from 'playwright';
import {catalog, fulfillAsset, launch, page as built} from './support/web.ts';

interface Person {user: string; display: string}
interface Group {id: number; name: string; owner: boolean; invite: string | null; members: Person[]}
const people = {alice: {user: 'alice', display: 'Alice'}, bob: {user: 'bob', display: 'Bob'}, cleo: {user: 'cleo', display: 'Cleo <b>'}};

function state() {
  return {
    social: {groups: [{id: 3, name: 'Spanish club', owner: true, invite: 'abc123', members: [people.alice, people.bob]}] as Group[], friends: [] as Person[], incoming: [people.cleo], outgoing: [] as Person[], public: false, muted: [] as Person[], blocked: undefined as Person[] | undefined},
    block: false,
    writes: [] as Record<string, unknown>[],
    boards: [] as string[],
    hidden: [] as string[],
  };
}

async function fixture(browser: Browser, width = 390, prepare = (_: ReturnType<typeof state>) => {}, locale = 'en-US') {
  const data = state();
  prepare(data);
  const context: BrowserContext = await browser.newContext({locale, viewport: {width, height: 850}});
  await context.route('**/*', async route => {
    const url = new URL(route.request().url()), pathname = url.pathname;
    if (['/friends', '/join/abc123', '/join/gone'].includes(pathname)) return route.fulfill({contentType: 'text/html', body: built('personal')});
    if (['/week', '/records'].includes(pathname)) return route.fulfill({contentType: 'text/html', body: built('index')});
    if (await fulfillAsset(route, pathname)) return;
    if (pathname === '/api/capabilities') return route.fulfill({json: {features: data.block ? ['block'] : []}});
    if (pathname === '/auth/status') return route.fulfill({json: {private_site: false, authenticated: true, registration: true, member: {user: 'alice'}}});
    if (pathname === '/api/social/alice') {
      if (route.request().method() === 'POST') {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        data.writes.push(body);
        if (body.action === 'befriend' && body.user === 'cleo') { data.social.incoming = []; data.social.friends = [people.cleo]; }
        if (body.action === 'befriend' && body.user === 'nobody') return route.fulfill({status: 404, json: {error: 'There is nobody with that username.'}});
        if (body.action === 'visibility') data.social.public = body.public as boolean;
        if (body.action === 'remove') data.social.groups[0]!.members = [people.alice];
        if (body.action === 'mute') data.social.muted = [people.bob];
        if (body.action === 'unmute') data.social.muted = [];
        if (body.action === 'block' && body.user === 'limit') return route.fulfill({status: 409, json: {error: 'limit'}});
        if (body.action === 'block' && body.user === 'bob') {
          data.social.friends = [];
          data.social.blocked = [people.bob];
        }
        if (body.action === 'unblock') data.social.blocked = undefined;
        if (body.action === 'befriend' && data.social.blocked?.some(person => person.user === body.user)) return route.fulfill({status: 409, json: {error: 'blocked'}});
        if (body.action === 'join') data.social.groups.push({id: 4, name: 'Joined', owner: false, invite: null, members: [people.alice]});
      }
      return route.fulfill({json: data.social});
    }
    if (pathname === '/api/invites/abc123') return route.fulfill({json: {name: 'Spanish club', members: 2}});
    if (pathname === '/api/invites/gone') return route.fulfill({status: 404, json: {error: 'gone'}});
    if (pathname === '/api/leaderboard/hidden/alice') {
      if (route.request().method() === 'POST') {
        assert.equal(route.request().headers()['x-ankiquest-csrf'], '1');
        const body = route.request().postDataJSON() as {action: string; user: string};
        data.writes.push(body);
        if (body.action === 'hide') data.hidden = [body.user];
        if (body.action === 'unhide') data.hidden = [];
      }
      return route.fulfill({json: data.hidden.map(user => people[user as keyof typeof people])});
    }
    if (pathname === '/api/leaderboard' || pathname === '/api/records') {
      data.boards.push(url.search);
      if (pathname === '/api/records') return route.fulfill({json: []});
      const alice = {...people.alice, level: 1, xp_total: 10, week_xp: 10, xp: 10, period: 'week', periods: {}, streak: 1, streak_state: 'safe', day_ends_at: 0, today_reviews: 1};
      if (!['global', 'known'].includes(url.searchParams.get('scope') ?? '')) return route.fulfill({json: [alice]});
      const bob = {...people.bob, level: 1, xp: 20, period: 'week', streak: 1, rank: 1};
      return route.fulfill({json: [bob, {...alice, rank: 2, me: true}].filter(row => !data.hidden.includes(row.user))});
    }
    if (pathname === '/api/week') return route.fulfill({json: {ends_at: Date.now() + 86400000, timezone: 'UTC'}});
    if (pathname === '/api/winners') return route.fulfill({json: {}});
    if (pathname === '/manifest.webmanifest') return route.fulfill({json: {name: 'AnkiQuest'}});
    if (pathname === '/icon.svg') return route.fulfill({contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg"/>'});
    return route.fulfill({status: 404, body: pathname});
  });
  const page: Page = await context.newPage(), errors: string[] = [];
  page.on('pageerror', error => errors.push(error.message));
  return {page, context, data, errors};
}

const noOverflow = async (page: Page) => {
  const size = await page.evaluate(() => ({width: innerWidth, scroll: document.documentElement.scrollWidth}));
  if (size.scroll > size.width) {
    const overflow = await page.evaluate(() => ({
      language: document.documentElement.lang,
      elements: [...document.querySelectorAll('body *')]
        .filter(el => el.getBoundingClientRect().right > innerWidth && el.closest('.site-nav') === null)
        .slice(0, 10).map(el => [el.tagName, el.id, el.className, el.getBoundingClientRect().right]),
    }));
    assert.fail(JSON.stringify({...size, ...overflow}));
  }
};

test('a blocked player is listed until unblocked and cannot be befriended meanwhile', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 320, data => { data.social.blocked = [people.bob]; });
    await f.page.goto('http://ankiquest.test/friends');
    await f.page.locator('#blocked-people').waitFor();
    assert.equal(await f.page.locator('#block-form').count(), 0);
    assert.equal(await f.page.locator('#blocked-people [data-report]').count(), 0);
    await f.page.locator('#friend-form [name=user]').fill('bob');
    await f.page.locator('#friend-form button').click();
    await f.page.locator('#social-status:has-text("Unblock them first")').waitFor();
    await noOverflow(f.page);
    await f.page.locator('#blocked-people [data-social]').click();
    await f.page.waitForFunction(() => !document.getElementById('blocked-people'));
    assert.deepEqual(f.data.writes.at(-1), {action: 'unblock', user: 'bob'});
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('reporting and withdrawing leave the player blocked', async t => {
  const browser = await launch();
  t.after(() => browser.close());
  const f = await fixture(browser, 320, data => {
    data.social.groups = [];
    data.social.blocked = [people.bob];
  });
  const receipt = 'ab'.repeat(32);
  const calls: unknown[] = [];
  await f.page.route('**/api/capabilities', route => route.fulfill({json: {features: ['block', 'reports']}}));
  await f.page.route('**/api/reports/**', route => {
    const req = route.request();
    calls.push([req.method(), new URL(req.url()).pathname, req.postDataJSON()]);
    return req.method() === 'DELETE' ? route.fulfill({status: 204}) : route.fulfill({json: {receipt}});
  });

  await f.page.goto('http://ankiquest.test/friends');
  const blocked = f.page.locator('#blocked-people');
  const report = blocked.getByRole('button', {name: 'Report', exact: true});
  await report.waitFor();
  await noOverflow(f.page);
  await report.click();
  const dialog = f.page.getByRole('dialog');
  await dialog.getByLabel('Choose a reason').selectOption('harassment');
  await dialog.getByRole('button', {name: 'Send report'}).click();
  await dialog.getByRole('button', {name: 'Withdraw report'}).click();
  await dialog.getByText('Report withdrawn', {exact: true}).waitFor();
  await dialog.getByRole('button', {name: 'Close'}).click();
  assert.deepEqual(calls, [
    ['POST', '/api/reports/alice', {source: {profile: 'bob'}, reason: 'harassment'}],
    ['DELETE', '/api/reports/alice/' + receipt, null],
  ]);
  assert.deepEqual(f.data.writes, []);
  assert.ok(await blocked.getByRole('button', {name: 'Unblock', exact: true}).isVisible());
  assert.deepEqual(f.errors, []);
});

test('muting a friend lists them under Muted until unmuted', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 320, data => { data.social.friends = [people.bob]; });
    await f.page.goto('http://ankiquest.test/friends');
    await f.page.getByRole('heading', {name: 'Groups', exact: true}).waitFor();
    assert.equal(await f.page.locator('[data-report]').count(), 0);
    assert.equal(await f.page.locator('#muted-people').count(), 0);
    const mute = f.page.locator('[data-social*="mute"]').first();
    await mute.click();
    assert.equal(f.data.writes.length, 0, 'muting asks first');
    assert.equal(await f.page.locator('#social-status').textContent(), "Mute Bob? You won't hear from them. They are not told.");
    await mute.click();
    await f.page.locator('#muted-people').waitFor();
    assert.deepEqual(f.data.writes.at(-1), {action: 'mute', user: 'bob'});
    assert.match((await f.page.locator('#muted-people').textContent())!, /Bob.*Unmute/s);
    assert.equal(await f.page.getByRole('button', {name: 'Mute', exact: true}).count(), 0, 'no one else here to mute');
    await noOverflow(f.page);
    await f.page.locator('#muted-people [data-social]').click();
    await f.page.waitForFunction(() => !document.getElementById('muted-people'));
    assert.deepEqual(f.data.writes.at(-1), {action: 'unmute', user: 'bob'});
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('leaving a pending social action for a form or pressing Escape cancels it', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 320, data => { data.social.friends = [people.bob]; });
    await f.page.goto('http://ankiquest.test/friends');
    const mute = f.page.locator('[data-social*="mute"]').first();
    const status = f.page.locator('#social-status');
    await mute.press('Enter');
    assert.equal(await mute.getAttribute('data-armed'), '1');
    await f.page.locator('#friend-form input').focus();
    assert.equal(await mute.textContent(), 'Mute');
    assert.equal(await status.textContent(), '');
    await mute.press('Enter');
    assert.equal(await mute.getAttribute('data-armed'), '1');
    await mute.press('Escape');
    assert.equal(await mute.textContent(), 'Mute');
    assert.equal(await status.textContent(), '');
    assert.deepEqual(f.data.writes, []);
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('switching from Mute to Remove cancels the first confirmation', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 320, data => { data.social.friends = [people.bob]; });
    await f.page.goto('http://ankiquest.test/friends');
    const mute = f.page.locator('[data-social*="mute"]').first();
    const remove = f.page.locator('[data-social*="unfriend"][data-confirm]').first();
    await mute.click();
    await remove.click();
    assert.equal(await mute.textContent(), 'Mute');
    assert.equal(await f.page.locator('[data-social][data-armed]').count(), 1);
    await mute.click();
    assert.equal(await remove.textContent(), 'Remove');
    assert.equal(await mute.textContent(), 'Tap again to confirm');
    assert.deepEqual(f.data.writes, []);
    await mute.click();
    await f.page.locator('#muted-people').waitFor();
    assert.deepEqual(f.data.writes, [{action: 'mute', user: 'bob'}]);
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('friends, groups and invite links', async () => {
  const browser = await launch();
  try {
    for (const width of [320, 1440]) {
      const f = await fixture(browser, width);
      await f.page.goto('http://ankiquest.test/friends');
      await f.page.getByRole('heading', {name: 'Groups', exact: true}).waitFor();
      assert.equal(await f.page.locator('b').count(), 0, 'display names are escaped');
      assert.equal(await f.page.locator('[data-invite-link]').inputValue(), 'http://ankiquest.test/join/abc123');
      await noOverflow(f.page);

      await f.page.getByRole('button', {name: 'Accept'}).click();
      await f.page.waitForFunction(() => document.getElementById('social-status')?.textContent === 'Saved.');
      assert.deepEqual(f.data.writes.at(-1), {action: 'befriend', user: 'cleo'});
      assert.match((await f.page.locator('.personal-settings').textContent())!, /Your friends.*Cleo/s);

      await f.page.locator('#friend-form [name="user"]').fill('Nobody');
      await f.page.locator('#friend-form button[type="submit"]').click();
      await f.page.waitForFunction(() => document.getElementById('social-status')?.textContent === 'There is nobody with that username.');
      assert.deepEqual(f.data.writes.at(-1), {action: 'befriend', user: 'nobody'});

      await f.page.locator('[data-social-public]').check();
      await f.page.waitForFunction(() => document.getElementById('social-status')?.textContent === 'Saved.');
      assert.deepEqual(f.data.writes.at(-1), {action: 'visibility', public: true});

      const remove = f.page.locator('.social-group button', {hasText: 'Remove'});
      await remove.click();
      assert.equal(await f.page.locator('.social-group [data-armed]').textContent(), 'Tap again to confirm');
      assert.equal(f.data.writes.at(-1)!.action, 'visibility', 'the first tap only asks for confirmation');
      await f.page.locator('.social-group [data-armed]').click();
      await f.page.waitForFunction(() => document.querySelectorAll('.social-group .list-row').length === 1);
      assert.deepEqual(f.data.writes.at(-1), {action: 'remove', group: 3, member: 'bob'});

      await f.page.goto('http://ankiquest.test/join/abc123');
      await f.page.getByRole('heading', {name: 'Spanish club'}).waitFor();
      await f.page.locator('#join-group').click();
      await f.page.waitForURL('**/friends');
      assert.deepEqual(f.data.writes.at(-1), {action: 'join', invite: 'abc123'});

      await f.page.goto('http://ankiquest.test/join/gone');
      await f.page.getByRole('heading', {name: 'This invite link is not valid any more.'}).waitFor();
      assert.deepEqual(f.errors, []);
      await f.context.close();
    }
  } finally {
    await browser.close();
  }
});

test('the leaderboard and records follow the chosen scope', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser);
    await f.page.goto('http://ankiquest.test/week');
    await f.page.locator('#board-scope').waitFor();
    assert.deepEqual(await f.page.locator('#board-scope option').allTextContents(), ['Friends and groups', 'Global', 'Everyone you know', 'Spanish club']);
    assert.equal(f.data.boards.at(-1), '?period=week', 'the server picks the default scope');
    const known = f.page.waitForResponse(response => response.url().endsWith('/api/leaderboard?period=week&scope=known'));
    await f.page.locator('#board-scope').selectOption('known');
    await known;
    await f.page.getByRole('button', {name: 'Hide Bob for me'}).waitFor();
    await f.page.goto('http://ankiquest.test/records');
    await f.page.locator('#board-scope').waitFor();
    assert.deepEqual(await f.page.locator('#board-scope option').allTextContents(), ['Friends and groups', 'Everyone', 'Spanish club']);
    assert.equal(f.data.boards.at(-1), '', 'Records ignores the saved leaderboard-only scope');
    await f.page.goto('http://ankiquest.test/week');
    await f.page.locator('#board-scope').waitFor();
    assert.equal(await f.page.locator('#board-scope').inputValue(), 'known');
    const groupBoard = f.page.waitForResponse(response => response.url().endsWith('/api/leaderboard?period=week&scope=group%3A3'));
    await f.page.locator('#board-scope').selectOption('group:3');
    await groupBoard;
    assert.equal(f.data.boards.at(-1), '?period=week&scope=group%3A3');
    await f.page.goto('http://ankiquest.test/records');
    await f.page.locator('#board-scope').waitFor();
    assert.equal(f.data.boards.at(-1), '?scope=group%3A3', 'the choice carries over to records');
    await noOverflow(f.page);
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('hide and restore a stranger without changing the ranks on Global', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 320);
    await f.page.goto('http://ankiquest.test/week');
    assert.equal(await f.page.getByRole('button', {name: /hide .* for me/i}).count(), 0);
    await f.page.locator('#board-scope').selectOption('global');
    await f.page.getByRole('button', {name: 'Hide Bob for me'}).click({timeout: 5000});
    await f.page.getByRole('link', {name: 'Bob', exact: true}).waitFor({state: 'hidden'});
    assert.deepEqual(f.data.writes.at(-1), {action: 'hide', user: 'bob'});
    assert.equal(await f.page.locator('.board .rank').textContent(), '🥈');
    assert.equal(await f.page.getByRole('button', {name: 'Hide Alice for me'}).count(), 0);
    await noOverflow(f.page);

    assert.equal(await f.page.locator('#hidden-players li span').textContent(), 'Bob (bob)');
    await f.page.getByRole('button', {name: 'Show Bob again'}).click();
    await f.page.getByRole('link', {name: 'Bob', exact: true}).waitFor();
    assert.deepEqual(f.data.writes.at(-1), {action: 'unhide', user: 'bob'});
    assert.deepEqual(f.errors, []);
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('switching accounts clears the private hidden list immediately', async () => {
  const browser = await launch();
  try {
    const f = await fixture(browser, 390, data => { data.hidden = ['bob']; });
    await f.page.goto('http://ankiquest.test/week');
    await f.page.locator('#board-scope').selectOption('global');
    await f.page.locator('#hidden-players summary').click();
    await f.page.getByRole('button', {name: 'Show Bob again'}).waitFor();

    const gone = await f.page.evaluate(() => {
      window.ankiquestSession = {user: 'cleo'};
      dispatchEvent(new Event('ankiquest-auth'));
      return !document.querySelector('#hidden-players');
    });
    assert.equal(gone, true, 'an account switch clears the old owner’s private choices before a network request');
    await f.context.close();
  } finally {
    await browser.close();
  }
});

test('blocking names the player, asks first, handles limits and leaves an unblock action', async () => {
  const browser = await launch();
  try {
    for (const width of [320, 1440]) {
      const f = await fixture(browser, width, data => {
        data.block = true;
        data.social.friends = [people.bob];
        data.social.muted = [people.cleo];
      });
      await f.page.goto('http://ankiquest.test/friends');
      const form = f.page.locator('#block-form');
      await form.waitFor();
      const names = await form.locator('option').evaluateAll(options => options.map(o => o.getAttribute('value')).sort());
      assert.deepEqual(names, ['bob', 'cleo']);
      assert.equal(await form.locator('b').count(), 0);
      await noOverflow(f.page);
      const input = form.locator('input');
      const button = form.locator('button');
      await input.fill('Alice');
      await button.click();
      assert.match(await f.page.locator('#social-status').innerText(), /yourself/);
      await input.fill(' Bob ');
      let message = '';
      f.page.once('dialog', async dialog => { message = dialog.message(); await dialog.dismiss(); });
      await button.click();
      assert.match(message, /Block bob\?.*friendship/);
      assert.equal(f.data.writes.length, 0);
      await input.fill('limit');
      f.page.once('dialog', dialog => dialog.accept());
      await button.click();
      await f.page.locator('#social-status:has-text("block limit")').waitFor();
      await input.fill('BOB');
      f.page.once('dialog', dialog => dialog.accept());
      await button.click();
      await f.page.locator('#blocked-people').waitFor();
      assert.deepEqual(f.data.writes.at(-1), {action: 'block', user: 'bob'});
      assert.equal(await form.locator('option[value="bob"]').count(), 0);
      await noOverflow(f.page);
      await f.page.locator('#blocked-people [data-social]').click();
      await f.page.waitForFunction(() => !document.getElementById('blocked-people'));
      assert.deepEqual(f.data.writes.at(-1), {action: 'unblock', user: 'bob'});
      assert.deepEqual(f.errors, []);
      await f.context.close();
    }
  } finally {
    await browser.close();
  }
});

test('block and unblock fit at 320px and work from the keyboard in each language', async () => {
  const browser = await launch();
  try {
    for (const language of ['en', 'de', 'es', 'fr', 'pt'] as const) {
      const labels = language === 'en' ? null : catalog(language);
      const label = (key: string) => labels ? labels[key]! : key;
      const f = await fixture(browser, 320, data => {
        data.block = true;
        data.social.friends = [people.bob];
      }, language);
      await f.page.goto('http://ankiquest.test/friends');
      const form = f.page.locator('#block-form');
      await form.waitFor();
      assert.equal(await f.page.locator('html').getAttribute('lang'), language);
      const input = form.getByLabel(label('Username'), {exact: true});
      const block = form.getByRole('button', {name: label('Block'), exact: true});
      assert.equal(await input.getAttribute('aria-describedby'), 'block-hint');
      assert.equal(await f.page.locator('#block-hint').innerText(), label('Enter a username or choose someone you know.'));
      const fits = async (control: typeof input) => {
        const box = await control.boundingBox();
        assert(box && box.x >= 0 && box.x + box.width <= 320 && box.height >= 24, language);
        assert(await control.evaluate(el => el.scrollWidth <= el.clientWidth), language);
      };
      await fits(input);
      await fits(block);
      await noOverflow(f.page);
      await input.fill('bob');
      await input.press('Tab');
      assert(await block.evaluate(el => el === document.activeElement), language);
      f.page.once('dialog', dialog => dialog.accept());
      await f.page.keyboard.press('Enter');
      const unblock = f.page.locator('#blocked-people').getByRole('button', {name: label('Unblock'), exact: true});
      await unblock.waitFor();
      await fits(unblock);
      await noOverflow(f.page);
      await unblock.press('Enter');
      await f.page.waitForFunction(() => !document.getElementById('blocked-people'));
      assert.deepEqual(f.data.writes, [{action: 'block', user: 'bob'}, {action: 'unblock', user: 'bob'}]);
      assert.deepEqual(f.errors, []);
      await f.context.close();
    }
  } finally {
    await browser.close();
  }
});
