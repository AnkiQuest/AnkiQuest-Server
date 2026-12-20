// Exercise the real leaderboard renderer in both supported languages and themes.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {addSite, launch, open, page as built, prefix, root, script} from './support/web.ts';
const html = built('index');
const renderer = prefix('pages/index', 'async function render(');
const styles = [...html.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/g)].map(match => match[1]).join('\n');
const scaffold = html.match(/<body\b[^>]*>([\s\S]*?)<script>/)![1];

(async () => {
  const browser = await launch();
  let checks = 0;
  try {
    for (const locale of ['en-US','es-ES']) for (const width of [320,390,1440]) for (const colorScheme of ['light','dark'] as const) {
      const page = await browser.newPage({locale, viewport:{width,height:800}, colorScheme});
      await open(page, `<html><head><style>${fs.readFileSync(path.join(root,'static/site.css'),'utf8')}\n${fs.readFileSync(path.join(root,'static/avatars.css'),'utf8')}\n${styles}</style></head><body>${scaffold}</body></html>`);
      await page.addScriptTag({content:script('avatars')});
      await addSite(page);
      await page.addScriptTag({content:renderer});
      await page.evaluate(() => {
        const rows = ['studied','pending','protected'].map((streak_state,index) => ({user:streak_state,display:'Friend '+index,xp:100-index,level:index===0?12345:1,streak:27,today_reviews:index===0?1:0,streak_state,day_ends_at:Date.now()+3600000}));
        app.innerHTML = board(rows,'me');
      });
      const states = await page.locator('.board .streak').evaluateAll((elements: HTMLElement[]) => elements.map(element => ({state:element.dataset.streakState,label:element.getAttribute('aria-label')!,title:element.title,text:element.textContent,color:getComputedStyle(element).color,svg:!!element.querySelector('svg')})));
      assert.deepEqual(states.map(item=>item.state), ['studied','pending','protected']);
      assert.equal(new Set(states.map(item=>item.color)).size,3);
      for (const item of states) { assert(item.svg); assert(item.text.includes('27')); assert(item.label.includes('27')); assert.equal(item.label,item.title); }
      // The level goes through `num`, so it keeps the language's thousands separator.
      assert.match(await page.locator('.board .lvl').first().innerText(), /12[.,]345/);
      assert(states[0]!.label.includes(locale==='es-ES'?'Estudió hoy':'Studied today'));
      assert(states[1]!.label.includes(locale==='es-ES'?'Aún no ha estudiado':'Not studied yet'));
      assert(states[2]!.label.includes(locale==='es-ES'?'Racha protegida':'Streak protected'));
      assert(states[2]!.label.includes(locale==='es-ES'?'Aún no ha estudiado':'Not studied yet'));
      // A day kept by observed answers (AnkiQuest Lite) reads as studied, with the time unknown,
      // and XP that includes them is marked.
      await page.evaluate(() => {
        const row = {user:'lite',display:'Lite',xp:30,level:1,streak:4,today_reviews:3,streak_state:'unverified',day_ends_at:Date.now()+3600000,streak_minutes:10,today_minutes:0};
        app.innerHTML = board([{...row,xp_source:'observed'},{...row,user:'exact',streak_state:'studied',xp_source:'exact'}],'me');
      });
      const lite = await page.locator('.board .streak').evaluateAll((elements: HTMLElement[]) => elements.map(element => ({state:element.dataset.streakState,label:element.getAttribute('aria-label')!})));
      assert.deepEqual(lite.map(item=>item.state), ['studied','studied']);
      assert(lite[0]!.label.includes(locale==='es-ES'?'Estudiado hoy · tiempo desconocido':'Studied today · time not known'));
      assert.deepEqual(await page.locator('.board .observed-xp').allTextContents(), [locale==='es-ES'?'Observado':'Observed']);
      checks++;
      // Right after the weekly reset, a player whose day began before it still adds to last week.
      await page.evaluate(() => {
        const row = {user:'west',display:'West',xp:0,level:1,streak:0,today_reviews:3,streak_state:'pending',day_ends_at:Date.now()+3600000};
        app.innerHTML = board([{...row,xp:5},{...row,user:'east',closing_xp:1234},{...row,user:'stale',closing_xp:9,day_ends_at:Date.now()-1000}],'me')
          + weekNotice({xp:1234,ends_at:Date.now()+3600000},undefined) + weekNotice({xp:5,ends_at:Date.now()-1000},undefined) + weekNotice(undefined,undefined);
      });
      const closing = await page.locator('.board .closing-xp').allTextContents();
      assert.equal(closing.length,1);
      assert.match(closing[0]!,locale==='es-ES'?/1[., ]?234 XP aún cuentan para la semana pasada/:/1,234 XP still counting for last week/);
      const notices = await page.locator('.closing-week').allTextContents();
      assert.equal(notices.length,1);
      assert.match(notices[0]!,locale==='es-ES'?/La semana pasada aún cuenta: 1[., ]?234 XP · cierra a las \d\d:\d\d/:/Last week still counting: 1,234 XP · closes at \d\d:\d\d/);
      // Before the board switches, a player whose Monday began already adds to next week.
      await page.evaluate(() => {
        const row = {user:'east',display:'East',xp:0,level:1,streak:0,today_reviews:3,streak_state:'pending',day_ends_at:Date.now()+3600000};
        weekEnds = Date.now()+3600000;
        app.innerHTML = board([{...row,next_xp:1234},{...row,user:'west',xp:5}],'me')
          + weekNotice(undefined,{xp:1234,starts_at:Date.now()+3600000}) + weekNotice(undefined,{xp:5,starts_at:Date.now()-1000}) + weekNotice(undefined,undefined);
      });
      const next = await page.locator('.board .next-xp').allTextContents();
      assert.equal(next.length,1);
      assert.match(next[0]!,locale==='es-ES'?/1[.,\s\u00a0]?234 XP ya cuentan para la próxima semana/:/1,234 XP already counting for next week/);
      const nextNotices = await page.locator('.next-week').allTextContents();
      assert.equal(nextNotices.length,1);
      assert.match(nextNotices[0]!,locale==='es-ES'?/La próxima semana ya cuenta: 1[.,\s\u00a0]?234 XP · la clasificación cambia a las \d\d:\d\d/:/Next week already counting: 1,234 XP · the board switches at \d\d:\d\d/);
      // Once the board has switched, a cached next_xp no longer shows.
      assert.equal(await page.evaluate(() => { weekEnds = 0; return board([{user:'east',display:'East',xp:0,level:1,streak:0,next_xp:9}],'me').includes('next-xp'); }),false);
      assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
      await page.evaluate(() => {
        const rows = ['studied','pending','protected'].map((streak_state,index) => ({user:streak_state,display:'Friend '+index,xp:100-index,level:1,streak:27,today_reviews:index===0?1:0,streak_state,day_ends_at:Date.now()+3600000}));
        app.innerHTML = board(rows,'me');
      });
      assert.equal(await page.locator('.streak[data-streak-state="pending"] .streak-clock').count(),1);
      assert.equal(await page.locator('.streak[data-streak-state="protected"] .streak-snowflake').count(),1);
      assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
      if (process.env.ANKIQUEST_STREAK_EVIDENCE && width===390 && colorScheme==='dark' && locale==='en-US') {
        await page.screenshot({path:process.env.ANKIQUEST_STREAK_EVIDENCE,fullPage:true});
      }
      // Old servers, an expired cached study day, and zero streaks must not claim activity.
      await page.evaluate(() => {
        const rows = [{user:'old',display:'Old',streak:3,today_reviews:0},{user:'expired',display:'Expired',streak:4,today_reviews:2,streak_state:'studied',day_ends_at:Date.now()-1},{user:'none',display:'None',streak:0,today_reviews:0}].map(row=>({...row,xp:100,level:1}));
        app.innerHTML=board(rows,'me');
      });
      assert.equal(await page.locator('.streak[data-streak-state="pending"]').count(),1);
      assert.equal(await page.locator('.streak[data-streak-state="unknown"]').count(),1);
      assert.equal(await page.locator('.streak').count(),2);
      await page.evaluate(() => {
        const rows = [{user:'short',display:'Short',streak:5,today_reviews:12,today_minutes:6,streak_minutes:10,streak_state:'pending'},{user:'long',display:'Long',streak:5,today_reviews:30,today_minutes:12,streak_minutes:10,streak_state:'studied'}].map(row=>({...row,xp:100,level:1,day_ends_at:Date.now()+3600000}));
        app.innerHTML=board(rows,'me');
      });
      const short = page.locator('.streak[data-streak-state="pending"]');
      assert.equal(await short.count(),1);
      assert((await short.getAttribute('aria-label'))!.includes(locale==='es-ES'?'6 de 10 minutos hoy':'6 of 10 minutes today'));
      assert.equal(await page.locator('.streak[data-streak-state="studied"]').count(),1);
      // The heatmap colours each day by the server's verdict, and an older server's cells as before.
      // Levels are against the lifetime average of 6 reviews a day: 12 is twice it (l3), 3 is half (l1).
      await page.evaluate(() => {
        const day = (date: string, extra: object) => ({date,reviews:12,xp:120,frozen:false,minutes:12,streak_minutes:10,...extra});
        app.innerHTML = `<div class="heat">${heat([day('2026-11-02',{state:'met'}),day('2026-11-03',{state:'short',minutes:6}),day('2026-11-04',{state:'frozen',frozen:true}),day('2026-11-05',{state:'skipped',frozen:true}),day('2026-11-06',{state:'none',reviews:0,minutes:0}),{date:'2026-11-07',reviews:3,xp:30,frozen:false},{date:'2026-11-08',reviews:3,xp:30,frozen:true},day('2026-11-09',{state:'unverified',minutes:0})],{reviews:60,days_active:10})}</div>`;
      });
      const cells = await page.locator('.heat i:not(.pad)').evaluateAll((elements: HTMLElement[]) => elements.map(element => [element.className, element.title, getComputedStyle(element).boxShadow]));
      assert.deepEqual(cells.map(cell => cell[0]), ['l3','short','frozen','frozen','l0','l1','frozen','l3']);
      assert.match(cells[7]![1]!, locale==='es-ES' ? /Tiempo desconocido/ : /Time not known/);
      assert.match(cells[1]![1]!, locale==='es-ES' ? /6 de 10 minutos · Por debajo del mínimo para la racha/ : /6 of 10 minutes · Short of the streak minimum/);
      assert.notEqual(cells[1]![2], 'none');
      checks++;
      await page.close();
    }
  } finally { await browser.close(); }
  console.log(`PASS: ${checks} English/Spanish streak-status layouts, accessibility, old-server and rollover cases.`);
})().catch(error=>{console.error(error);process.exitCode=1;});
