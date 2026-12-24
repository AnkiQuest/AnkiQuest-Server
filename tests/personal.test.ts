// Browser checks for the personal pages using the production assets and scoped API fixtures.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import type {Browser, Page} from 'playwright';
import {fulfillAsset, launch, page as built} from './support/web.ts';
const now = Date.now();
const token = 'test-owner-token';
const initial = () => ({
  member:true,
  profile:{user:'alice',display:'Alice <img src=x onerror=alert(1)>',today:{reviews:12,xp:150},streak:5,level:3,quests:[{title:'Review 10 cards',progress:10,target:10,reward:50,done:true},{title:'Review 20 cards',progress:12,target:20,reward:50,done:false}],closing_week:{xp:1234,ends_at:now+3600000}} as Record<string,unknown>,
  study:{year:2026,years:[2026,2025],days:[{date:'2026-09-22',reviews:9,time_ms:200000,xp:90,new_cards:0,streak:1,frozen:true,streak_minutes:10,state:'frozen'},{date:'2026-09-23',reviews:12,time_ms:400000,xp:120,new_cards:0,streak:1,frozen:false,streak_minutes:10,state:'short'},{date:'2026-09-24',reviews:1,time_ms:30000,xp:12,new_cards:0,streak:1,frozen:false},{date:'2026-09-25',reviews:3,time_ms:120000,xp:41,new_cards:1,streak:2,frozen:false},{date:'2026-09-26',reviews:0,time_ms:0,xp:0,new_cards:0,streak:2,frozen:true}],last_review_at:now-60000,last_received_at:now,latest_session:{started_at:now-180000,ended_at:now-60000,reviews:2,time_ms:90000,new_cards:1}},
  challenges:{challenges:[{id:7,title:'Seven days together',status:'active',members:[{user:'alice',status:'invited'}]}]},
  activity:{items:[],unread_count:2},
  reminders:{gentle_daily:false,urgent_streak:false,freeze_used:false,freeze_refill:false,milestone:false,weekly_closing:false,weekly_recap:false,reminder_hour:20,quiet_start:22,quiet_end:9,daily_limit:2},
  companion:{companion:'aki'},
  // A server before milestones has no unlocks; `companionHeader` is what the last companion save sent.
  unlocks:null as null|{unlocks:string[],progress:Record<string,{kind:string,value:number,goal:number}>},
  companionHeader:null as string|null,
  // The companions the last activity request said this page draws.
  artHeader:null as string|null,
  freezes:{enabled:false,freezes:1,capacity:3,rest_days:[6]},
  nudges:{receiving:true,automatic_receiving:false,friends:[{user:'bob',display:'Bob',muted_by_me:false,enabled:true,sent_today:false}]},
  subscriptions:{enabled:true,unsubscribed_senders:[],muted_senders:['carol'],sharing_senders:['bob'],senders:[{user:'bob',display:'Bob'}]},
  decks:{decks:[{id:'1',name:'Spanish',enabled:false,recipients:[]}],recipients:[{user:'bob',display:'Bob'}],nudges:false,celebrations:true},
  writes:[] as {pathname:string,body:Record<string,unknown>}[],
});
type Settings = 'companion'|'reminders'|'freezes'|'nudges'|'subscriptions'|'decks';
async function fixture(browser: Browser, options: {member?:boolean,locale?:string,width?:number,theme?:'light'|'dark'}={}) {
  const data = initial();
  if(options.member === false)data.member=false;
  const context = await browser.newContext({locale:options.locale||'en-US',viewport:{width:options.width||390,height:850},colorScheme:options.theme||'light'});
  await context.route('**/*', async route => {
    const url=new URL(route.request().url()), pathname=url.pathname, method=route.request().method();
    if(['/today','/history','/settings'].includes(pathname))return route.fulfill({contentType:'text/html',body:built('personal')});
    if(await fulfillAsset(route,pathname))return;
    if(pathname==='/auth/status')return route.fulfill({json:{private_site:true,authenticated:true,member:data.member?{user:'alice'}:null}});
    if(pathname==='/auth/session'){data.member=true;return route.fulfill({json:{}});}
    if(pathname==='/auth/logout'){data.member=false;return route.fulfill({json:{}});}
    if(pathname==='/api/profile/alice')return route.fulfill({json:data.profile});
    if(pathname==='/api/study/alice')return route.fulfill({json:url.searchParams.get('year')==='2025'?{...data.study,year:2025,days:[{date:'2025-06-20',reviews:4,time_ms:120000,xp:40,new_cards:1,streak:1,frozen:false}]}:data.study});
    if(pathname==='/api/activity/alice'){data.artHeader=route.request().headers()['x-ankiquest-companion-art']??null;return route.fulfill({json:data.activity});}
    if(pathname==='/api/community/challenges/alice')return route.fulfill({json:data.challenges});
    if(pathname==='/api/unlocks/alice'&&data.unlocks)return route.fulfill({json:data.unlocks});
    if(pathname==='/api/companion/alice'&&method==='POST')data.companionHeader=route.request().headers()['x-ankiquest-companions']??null;
    const settings: Record<string,Settings>={'/api/companion/alice':'companion','/api/community/reminders/alice':'reminders','/api/streak-freezes/alice':'freezes','/api/friend-nudges/alice':'nudges','/api/deck-subscriptions/alice':'subscriptions','/api/decks/alice':'decks'};
    const key=settings[pathname];
    if(key) {
      if(method==='POST'){const body=route.request().postDataJSON() as Record<string,unknown>;data.writes.push({pathname,body});Object.assign(data,{[key]:{...data[key],...body}});}
      return route.fulfill({json:data[key]});
    }
    if(pathname.startsWith('/api/friend-nudges/alice/')) {
      const body=route.request().postDataJSON() as {enabled:boolean};data.writes.push({pathname,body});
      if(pathname.endsWith('/automatic'))data.nudges.automatic_receiving=body.enabled;
      else if(pathname.endsWith('/receiving'))data.nudges.receiving=body.enabled;
      else data.nudges.friends[0]!.muted_by_me=!body.enabled;
      return route.fulfill({status:204});
    }
    if(pathname==='/manifest.webmanifest')return route.fulfill({json:{name:'AnkiQuest'}});
    if(pathname==='/icon.svg')return route.fulfill({contentType:'image/svg+xml',body:'<svg xmlns="http://www.w3.org/2000/svg"/>'});
    return route.fulfill({status:404,body:pathname});
  });
  const page=await context.newPage(), errors: string[]=[];
  page.on('pageerror',error=>errors.push(error.message));
  return {page,context,data,errors};
}
async function noOverflow(page: Page,label: string){const size=await page.evaluate(()=>({width:innerWidth,scroll:document.documentElement.scrollWidth}));assert(size.scroll<=size.width,`${label}: ${JSON.stringify(size)}`);}
(async()=>{
  const browser=await launch();
  const screenshots=process.env.ANKIQUEST_PERSONAL_QA_DIR;
  if(screenshots)fs.mkdirSync(screenshots,{recursive:true});
  let checks=0;
  try {
    for(const width of [320,390,1440])for(const theme of ['light','dark'] as const) {
      const f=await fixture(browser,{width,theme});
      await f.page.goto('http://ankiquest.test/today');
      await f.page.getByRole('heading',{name:/Alice/}).waitFor();
      assert.equal(await f.page.locator('img[onerror]').count(),0);
      assert.equal(await f.page.locator('.personal-quest').count(),2);
      assert.equal(f.data.artHeader,'aki, ankilope, bluma');
      assert.equal(await f.page.locator('.personal-summary strong').first().textContent(),'2');
      assert.match((await f.page.locator('.personal-stamp').textContent())!,/Study data updated/);
      assert.match((await f.page.locator('#closing-week').textContent())!,/^Last week still counting: 1,234 XP · closes at \d\d:\d\d(\s?[AP]M)?$/);
      assert.equal(await f.page.locator('#next-week').count(),0);
      assert.match((await f.page.locator('a[href="/community#challenge-7"]').getAttribute('href'))!,/challenge-7/);
      assert.match((await f.page.locator('a[href="/community#activity"]').textContent())!,/2 new updates/);
      await noOverflow(f.page,`today ${width} ${theme}`);
      if(screenshots && width===390)await f.page.screenshot({path:path.join(screenshots,`today-${theme}.png`),fullPage:true});
      // The server sends at most one of the two: here the player's next week has begun before the board's.
      const {closing_week:closing,...rest}=f.data.profile;
      f.data.profile={...rest,next_week:{xp:99,starts_at:now+3600000}};
      await f.page.reload();
      await f.page.locator('#next-week').waitFor();
      assert.match((await f.page.locator('#next-week').textContent())!,/^Next week already counting: 99 XP · the board switches at \d\d:\d\d(\s?[AP]M)?$/);
      assert.equal(await f.page.locator('#closing-week').count(),0);
      f.data.profile={...rest,closing_week:closing};
      await f.page.goto('http://ankiquest.test/history');
      await f.page.locator('[data-day="2026-09-25"]').click();
      assert.match((await f.page.locator('#day-detail').textContent())!,/41/);
      assert.equal(await f.page.locator('[data-day="2026-09-25"]').getAttribute('aria-pressed'),'true');
      // The server's verdict colours a day: reviews short of the minimum, or covered by a freeze, are not a study day.
      const short=f.page.locator('[data-day="2026-09-23"]'), frozen=f.page.locator('[data-day="2026-09-22"]');
      assert.deepEqual([await short.getAttribute('data-state'),await short.getAttribute('data-level')],['short','0']);
      assert.match((await short.getAttribute('aria-label'))!,/6 of 10 minutes · Short of the streak minimum/);
      assert.deepEqual([await frozen.getAttribute('data-frozen'),await frozen.getAttribute('data-level')],['true','0']);
      assert.equal(await f.page.locator('[data-day="2026-09-24"]').getAttribute('data-state'),'met',"an older server's day with reviews");
      await short.click();
      assert.match((await f.page.locator('#day-detail').textContent())!,/6 of 10 minutes · Short of the streak minimum/);
      await f.page.locator('#history-year').selectOption('2025');
      await f.page.locator('[data-day="2025-06-20"]').waitFor();
      await noOverflow(f.page,`history ${width} ${theme}`);
      if(screenshots && width===390)await f.page.screenshot({path:path.join(screenshots,`history-${theme}.png`),fullPage:true});
      assert.deepEqual(f.errors,[]);
      await f.context.close();checks++;
    }
    const f=await fixture(browser);
    await f.page.goto('http://ankiquest.test/settings');
    await f.page.locator('#reminders-form').waitFor();
    assert.equal(await f.page.locator('[data-report-list]').count(),0);
    await f.page.locator('#companion-form [value="ankilope"]').check();
    await f.page.locator('#companion-form button[type="submit"]').click();
    await f.page.waitForFunction(()=>document.querySelector('#companion-form .status')?.textContent.includes('Saved'));
    assert.deepEqual(f.data.writes.at(-1),{pathname:'/api/companion/alice',body:{companion:'ankilope'}});
    assert.equal(await f.page.evaluate(()=>document.documentElement.dataset.companion),'ankilope');
    await f.page.locator('#companion-form [value="none"]').check();
    await f.page.locator('#companion-form button[type="submit"]').click();
    await f.page.waitForFunction(()=>document.documentElement.dataset.companion==='none');
    assert.equal(f.data.companion.companion,'none');
    assert.equal(f.data.companionHeader,'milestones');
    if(screenshots)await f.page.screenshot({path:path.join(screenshots,'settings-light.png'),fullPage:true});
    await f.page.locator('#reminders-form [name="gentle_daily"]').check();
    await f.page.locator('#freeze-toggle').check();
    await f.page.waitForFunction(()=>document.querySelector('#freeze-status')?.textContent.includes('Saved'));
    assert.deepEqual(f.data.writes.at(-1),{pathname:'/api/streak-freezes/alice',body:{enabled:true}});
    assert(await f.page.locator('[data-rest-day="6"]').isChecked());
    assert.doesNotMatch((await f.page.locator('#rest-days').innerText()),/^,$/m,'only weekdays are listed');
    await f.page.locator('[data-rest-day="7"]').check();
    await f.page.locator('[data-rest-day="1"]:disabled').waitFor();
    assert.deepEqual(f.data.writes.at(-1),{pathname:'/api/streak-freezes/alice',body:{rest_days:[6,7]}});
    assert(await f.page.locator('#reminders-form [name="gentle_daily"]').isChecked(),'saving a different card keeps unsaved reminder edits');
    await f.page.locator('#reminders-form button[type="submit"]').click();
    await f.page.waitForFunction(()=>document.querySelector('#reminders-form .status')?.textContent.includes('Saved'));
    assert.equal(f.data.writes.at(-1)!.body.gentle_daily,true);
    await f.page.locator('[data-nudge-field="automatic"]').check();
    await f.page.waitForFunction(()=>document.querySelector('#nudge-status')?.textContent.includes('Saved'));
    assert.equal(f.data.writes.at(-1)!.pathname,'/api/friend-nudges/alice/automatic');
    await f.page.locator('#subscriptions-form [data-unsubscribe="bob"]').check();
    await f.page.locator('#subscriptions-form button[type="submit"]').click();
    await f.page.waitForFunction(()=>document.querySelector('#subscriptions-form .status')?.textContent.includes('Saved'));
    assert.deepEqual(f.data.writes.at(-1)!.body.unsubscribed_senders,['bob','carol'],'saving keeps earlier mutes as unsubscribes');
    await f.page.locator('#decks-form summary').click();
    await f.page.locator('[data-deck-enabled]').check();
    await f.page.locator('[data-deck-recipient="bob"]').check();
    await f.page.locator('#decks-form button[type="submit"]').click();
    await f.page.waitForFunction(()=>document.querySelector('#decks-form .status')?.textContent.includes('Saved'));
    assert.deepEqual(f.data.writes.at(-1)!.body.decks,[{id:'1',enabled:true,recipients:['bob']}]);
    assert.deepEqual(f.errors,[]);checks++;await f.context.close();
    // The leaderboard links to cards on /settings; they render after loading, so the page scrolls itself.
    for(const card of ['deck-sharing','deck-alerts','streak-protection']) {
      const linked=await fixture(browser);
      await linked.page.goto('http://ankiquest.test/settings#'+card);
      await linked.page.locator('#'+card+' form, #'+card+' #freeze-toggle').first().waitFor();
      await linked.page.waitForFunction(id=>{const top=document.getElementById(id)!.getBoundingClientRect().top;return scrollY>0&&top>=-1&&top<innerHeight/2;},card);
      if(card==='deck-sharing')assert(await linked.page.locator('#deck-sharing details').evaluate((details: HTMLDetailsElement)=>details.open),'a linked deck card opens its deck list');
      assert.deepEqual(linked.errors,[]);checks++;await linked.context.close();
    }
    const gate=await fixture(browser,{member:false});
    await gate.page.goto('http://ankiquest.test/today');
    await gate.page.locator('#personal-gate:visible').waitFor();
    await gate.page.locator('[name="user"]').fill('alice');
    await gate.page.locator('[name="token"]').fill(token);
    await gate.page.locator('#personal-connect button').click();
    await gate.page.getByRole('heading',{name:/Alice/}).waitFor();
    assert.equal(await gate.page.locator('[name="token"]').inputValue(),'');
    assert.deepEqual(gate.errors,[]);checks++;await gate.context.close();
    const spanish=await fixture(browser,{locale:'es-ES'});
    await spanish.page.goto('http://ankiquest.test/settings');
    await spanish.page.getByRole('heading',{name:'Tus ajustes'}).waitFor();
    assert.equal(await spanish.page.locator('[data-personal-tab=settings]').textContent(),'Ajustes');
    await spanish.page.goto('http://ankiquest.test/today');
    await spanish.page.getByRole('heading',{name:'Última sesión sincronizada'}).waitFor();
    assert.deepEqual(spanish.errors,[]);checks++;await spanish.context.close();
    const future=await fixture(browser);
    const futureDate=new Date(Date.now()+3*86400000).toISOString().slice(0,10);
    future.data.study.year=Number(futureDate.slice(0,4));
    future.data.study.years=[future.data.study.year];
    future.data.study.days=[{date:futureDate,reviews:2,time_ms:60000,xp:20,new_cards:1,streak:2,frozen:false}];
    await future.page.goto('http://ankiquest.test/history');
    await future.page.locator(`[data-day="${futureDate}"]:visible`).waitFor();
    assert.deepEqual(future.errors,[]);checks++;await future.context.close();

    // With milestones, a locked companion is a silhouette with its condition and progress, and
    // cannot be chosen; an unlocked one is a choice.
    const locked=await fixture(browser);
    locked.data.unlocks={unlocks:['bluma'],progress:{ankilope:{kind:'level',value:3,goal:30}}};
    await locked.page.goto('http://ankiquest.test/settings');
    await locked.page.locator('#companion-form').waitFor();
    const ankilope=locked.page.locator('#companion-form .companion-locked');
    const blumaFace=locked.page.locator('#companion-form label:has([value="bluma"]) img');
    assert.equal(await blumaFace.getAttribute('src'),'/bluma/face-192.png');
    assert.equal(await blumaFace.evaluate(img=>getComputedStyle(img).filter),'none');
    assert.equal(await ankilope.count(),1);
    assert.equal(await ankilope.locator('input').getAttribute('value'),'ankilope');
    assert.equal(await ankilope.locator('input').isDisabled(),true);
    assert.match(await ankilope.innerText(),/Reach level 30[\s\S]*Level 3 of 30/);
    assert.equal(await locked.page.locator('#companion-form [value="bluma"]').isDisabled(),false);
    locked.data.unlocks={unlocks:[],progress:{ankilope:{kind:'level',value:3,goal:30},bluma:{kind:'study_hours',value:6,goal:10}}};
    await locked.page.reload();
    await locked.page.locator('#companion-form').waitFor();
    assert.match(await locked.page.locator('#companion-form').innerText(),/Study for 10 hours in total[\s\S]*6 of 10 hours/);
    assert.equal(await locked.page.locator('#companion-form input:not([disabled])').count(),2,'Aki and no companion');
    // #61: Anki-tan is offered with her own face, and earned by a streak.
    locked.data.unlocks={unlocks:['anki_tan'],progress:{}};
    await locked.page.reload();
    await locked.page.locator('#companion-form').waitFor();
    const ankiTan=locked.page.locator('#companion-form label:has([value="anki_tan"])');
    assert.equal(await ankiTan.locator('input').isDisabled(),false);
    assert.equal(await ankiTan.locator('img').getAttribute('src'),'/anki-tan/face-192.png');
    assert.match(await ankiTan.innerText(),/Anki-tan/);
    locked.data.unlocks={unlocks:[],progress:{anki_tan:{kind:'streak',value:60,goal:66}}};
    await locked.page.reload();
    await locked.page.locator('#companion-form').waitFor();
    const lockedTan=locked.page.locator('#companion-form .companion-locked');
    assert.equal(await lockedTan.locator('input').getAttribute('value'),'anki_tan');
    assert.match(await lockedTan.innerText(),/Keep a 66-day streak[\s\S]*60 of 66 days/);
    assert.deepEqual(locked.errors,[]);checks++;await locked.context.close();
  } finally {await browser.close();}
  console.log(`PASS: ${checks} personal-page responsive, privacy, history and settings browser scenarios.`);
})().catch(error=>{console.error(error);process.exitCode=1;});
