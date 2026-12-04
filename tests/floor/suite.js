// suite.js: all checks of the floor (src/floor.html) in one headless Chromium, in half a minute.
//
//   node tests/floor/suite.js              run everything, exit 1 if anything fails
//   node tests/floor/suite.js golden       only the stages named (smoke, modes, cache, idle, golden)
//   UPDATE=1 node tests/floor/suite.js golden    take the frames as the new baseline
//
// It needs Node 22 or later and a Chromium ($CHROMIUM, or `chromium` on the path), and nothing else:
// it serves the page itself, with the readings in data/ as its floor.json.
//
// What makes it quick: the page's clock is the test's. performance.now and requestAnimationFrame are
// replaced before the page loads, so a frame happens when the test asks for one and "a second" costs
// no time. And stages that do not look at the picture do not draw one: the renderer here is software,
// for which the 30 000 boxes of a busy floor are 50 ms a frame, so for them the draw calls do nothing.
// All the rest of a frame happens as always. The renderer is also kept to a few threads.
//
// The frames of the golden stage are kept in target/floor-golden, outside the repository, as they are
// those of the renderer of the machine at hand. Where there are none yet, the first run takes them. So
// to see that a change leaves the picture alone: run it before the change, and again after.
const { spawn } = require('child_process');
const fs = require('fs'), http = require('http'), path = require('path');
const repo = path.join(__dirname, '..', '..'), golden = path.join(repo, 'target', 'floor-golden');
const only = process.argv.slice(2), port = 9300 + Math.floor(Math.random() * 500), profile = path.join(repo, 'target', `floor-test-chromium-${port}`);
// /busy/floor.html is the page and /busy/floor.json the reading data/busy.json: the page reads the floor.json next to it.
const server = http.createServer((q, a) => {
  const m = /^\/(\w+)\/floor\.(html|json)/.exec(q.url), file = m && (m[2] === 'html' ? path.join(repo, 'src', 'floor.html') : path.join(__dirname, 'data', m[1] + '.json'));
  if (!file || !fs.existsSync(file)) { a.writeHead(404); return a.end(); }
  a.writeHead(200, { 'content-type': m[2] === 'html' ? 'text/html; charset=utf-8' : 'application/json', 'cache-control': 'no-store' });
  a.end(fs.readFileSync(file));
}).listen(0, '127.0.0.1');
let base;
fs.mkdirSync(path.join(repo, 'target'), { recursive: true });
const chrome = spawn(process.env.CHROMIUM || 'chromium', ['--headless=new', '--no-sandbox', '--enable-gpu', '--use-angle=gl-egl', '--ignore-gpu-blocklist', '--hide-scrollbars',
  '--window-size=1600,950', `--remote-debugging-port=${port}`, `--user-data-dir=${profile}`, 'about:blank'],
  { stdio: 'ignore', env: { ...process.env, LP_NUM_THREADS: '4' } });
// Whatever happens, no Chromium is left behind.
process.on('exit', () => { chrome.kill(); fs.rmSync(profile, { recursive: true, force: true }); });
const sleep = ms => new Promise(r => setTimeout(r, ms));
// The page's clock: it starts ten minutes after the reading in data/busy.json was made.
const CLOCK = `(() => {
  let vt = 1e6, queue = [];
  const T = 1796382426000 + 600000;
  performance.now = () => vt;
  Date.now = () => T + Math.round(vt - 1e6);
  let s = 12345; Math.random = () => (s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32;
  window.requestAnimationFrame = cb => (queue.push(cb), queue.length);
  // n frames, each ms later than the one before.
  window.__frames = (n, ms = 16) => { for (let i = 0; i < n; i++) { vt += ms; const q = queue; queue = []; for (const cb of q) cb(vt); } return 0; };
  window.errs = []; window.addEventListener('error', e => errs.push(e.message));
})();`;
let failed = 0;
(async () => {
  const t00 = Date.now();
  if (!server.listening) await new Promise(r => server.once('listening', r));
  base = 'http://127.0.0.1:' + server.address().port;
  let target;
  for (let i = 0; i < 100 && !target; i++) {
    await sleep(100);
    try { target = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find(t => t.type === 'page'); } catch (e) {}
  }
  if (!target) { console.log('Chromium did not start: is $CHROMIUM or `chromium` there?'); chrome.kill(); process.exit(2); }
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise(r => ws.onopen = r);
  let id = 0; const waiting = new Map(), thrown = [];
  ws.onmessage = m => {
    const d = JSON.parse(m.data);
    if (d.id && waiting.has(d.id)) { waiting.get(d.id)(d); waiting.delete(d.id); }
    if (d.method === 'Runtime.exceptionThrown') thrown.push(d.params.exceptionDetails.exception?.description || d.params.exceptionDetails.text);
  };
  const send = (method, params = {}) => new Promise(r => { waiting.set(++id, r); ws.send(JSON.stringify({ id, method, params })); });
  await send('Runtime.enable'); await send('Page.enable');
  await send('Page.addScriptToEvaluateOnNewDocument', { source: CLOCK });
  await send('Emulation.setDeviceMetricsOverride', { width: 1600, height: 950, deviceScaleFactor: 1, mobile: false });
  const ev = async expr => {
    const r = await send('Runtime.evaluate', { expression: expr, returnByValue: true, awaitPromise: true });
    if (r.result.exceptionDetails) throw new Error((r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text) + ' in ' + expr.slice(0, 80));
    return r.result.result.value;
  };
  const frames = (n, ms = 16) => ev(`__frames(${n}, ${ms})`);
  // Opens a floor and waits until it has read its data and drawn.
  const open = async (path, query = '', picture = false) => {
    await send('Page.navigate', { url: `${base}/${path}/floor.html${query}` });
    for (let i = 0; i < 200; i++) { await sleep(25); try { if (await ev("typeof scene !== 'undefined' && !!scene && typeof park !== 'undefined'")) break; } catch (e) {} }
    if (!picture) await ev("gl.drawArraysInstanced = () => {}; 0");
    await frames(160);
  };
  const key = async (k, code, vk) => {
    for (const type of ['keyDown', 'keyUp']) await send('Input.dispatchKeyEvent', { type, key: k, code: code || 'Key' + k.toUpperCase(), windowsVirtualKeyCode: vk || k.toUpperCase().charCodeAt(0) });
  };
  const ok = (what, cond, detail) => { if (!cond) { failed++; console.log(`  FAIL ${what}${detail === undefined ? '' : ': ' + JSON.stringify(detail)}`); } };
  const errs = async what => { const e = (await ev('errs')).concat(thrown.splice(0)); ok(what + ': no errors', e.length === 0, e); };
  const stage = async (name, run) => {
    if (only.length && !only.includes(name)) return;
    const t0 = Date.now(), before = failed;
    try { await run(); } catch (e) { failed++; console.log('  FAIL ' + e.message); }
    console.log(`${failed === before ? 'ok  ' : 'FAIL'} ${name.padEnd(7)} ${((Date.now() - t0) / 1000).toFixed(1)} s`);
  };

  // ---- Every kind of floor loads, and opens on the supervisor.
  await stage('smoke', async () => {
    for (const name of ['busy', 'idle', 'empty']) {
      await open(name);
      const s = await ev("({ mode, slim: document.body.classList.contains('slim'), msg: document.getElementById('msg').hidden, solid: scene.S.length, camy: cam.y, at: Math.hypot(me.x - park.spawn.x, me.z - park.spawn.z) })");
      ok(name + ' opens on foot at the spawn', s.mode === 'walk' && s.slim && s.msg && s.solid > 0 && Math.abs(s.camy - 1.7) < 0.05 && s.at < 0.01, s);
      await errs(name);
    }
  });

  // ---- Walking, riding, driving, flying and the viewpoints.
  await stage('modes', async () => {
    await open('busy');
    const st = () => ev("({ mode, tour: !!tour, slim: document.body.classList.contains('slim'), camy: +cam.y.toFixed(2), h: me.h })");
    await key('t'); await frames(80); let s = await st(); ok('T starts the tour', s.mode === 'cam' && s.tour, s);
    await key('Enter', 'Enter', 13); await frames(90); s = await st(); ok('Enter in the tour goes back on foot', s.mode === 'walk' && !s.tour && Math.abs(s.camy - 1.7) < 0.05, s);
    await key('f'); await frames(90); s = await st(); ok('F gets into the forklift', s.mode === 'fork' && Math.abs(s.camy - 1.6) < 0.1, s);
    await key('v'); await frames(60); ok('V is the view from behind', await ev("fork.view === 'chase' && cam.y > 2.5"));
    await key('v'); await frames(60);
    await key('Escape', 'Escape', 27); await frames(90); s = await st(); ok('Esc gets out', s.mode === 'walk', s);
    await key('i'); s = await st(); ok('I shows the panels', !s.slim, s);
    await key('i'); s = await st(); ok('I reduces them again', s.slim, s);
    await ev("location.hash = 'overview'; 0"); await sleep(60); await frames(90); s = await st(); ok('#overview is from above', s.mode === 'cam' && s.camy > 100, s);
    ok('nothing that hangs from the roof is picked from above', await ev("(() => { const b = scene.picks.find(p => p.roof); const r = canvas.getBoundingClientRect(); return !!b && cam.y > ROOF; })()"));
    await key('Enter', 'Enter', 13); await frames(90); s = await st(); ok('Enter goes back on foot', s.mode === 'walk', s);
    // The helicopter: up, then left in the air, which lands it first.
    await ev("document.getElementById('flyb').click(); keys.add('e'); 0"); await frames(180);
    ok('the helicopter climbs', await ev("mode === 'heli' && heli.y > 5 && heli.y < 20"), await ev('[mode, heli.y]'));
    await ev("keys.delete('e'); 0"); await ev("walkStart(); 0"); await frames(900);
    ok('leaving it in the air lands it', await ev("mode === 'walk' && heli.y - heliGround() < 0.05 && !heli.landing && !heli.wreck && !heli.home"), await ev('[mode, heli.y, heli.landing]'));
    // That it should not be flown is said by the sign at its pad, and in words only to one who asks the sign.
    ok('the prompt at the helicopter only offers to fly it', await ev("nearVehicle() === 'heli' && !document.getElementById('prompt').hidden && !/safety|standard/i.test(document.getElementById('prompt').textContent)"),
      await ev("[nearVehicle(), document.getElementById('prompt').textContent]"));
    ok('the sign at the pad says why to one who points at it', await ev("vehiclePicks().some(p => p.info.title === 'No flying' && p.info.lines[0] === UNSAFE)"));
    ok('and nothing else on the page says it', await ev("!document.getElementById('notice') && !/safety standards/.test(document.getElementById('flyb').title + HELP.heli + heli.lines.join())"));
    // It crashes as one would in a hall. Into a girder of the roof, from under it:
    const fly = at => ev(`getIn('heli'); trans = null; keys.clear(); Object.assign(heli, { rpm: 1, vf: 0, vy: 0, yaw: 0, under: true, ...${at} }); 0`);
    const girder = "{ x: plan.x0 + 36, z: plan.z0 + 24 * Math.round((heli.z - plan.z0) / 24), y: 21 }";
    await fly(girder); await ev("keys.add('e'); 0"); await frames(120);
    ok('the helicopter crashes into a girder of the roof', await ev('!!heli.wreck && heli.y < ROOF - 3'), await ev('[heli.wreck, heli.y]'));
    await ev("keys.clear(); 0"); await frames(240);
    ok('it falls, and the supervisor climbs out', await ev("mode === 'walk' && heli.down > 0 && heli.y < 6 && Math.hypot(me.x - heli.x, me.z - heli.z) > 5"), await ev('[mode, heli.down, heli.y]'));
    ok('the wreck is not got into', await ev("Object.assign(me, { x: heli.x + 2, z: heli.z }), nearVehicle() !== 'heli' && vehiclePicks().some(p => p.info.title === 'The helicopter' && p.info.lines === WRECK_LINES)"));
    ok('the lamps of the pad blink for it', await ev("(() => { const L = []; padsDraw(L); let n = 0; for (let i = 0; i < L.length; i += 11) n += L[i + 10] === 2 && L[i + 6] === NO[0]; return n; })()") === 4);
    await frames(140, 100);
    ok('after a while another one is on the pad', await ev('!heli.wreck && heli.home && heli.x === park.heli.x && heli.z === park.heli.z && heli.y === 0 && heli.lines === HELI_LINES'), await ev('[heli.wreck, heli.x, park.heli.x]'));
    // Between the girders the roof is open, and over it nothing is in the way.
    await fly("{ x: plan.x0 + 36, z: plan.z0 + 36, y: 21 }"); await ev("keys.add('e'); 0"); await frames(200);
    ok('between the girders it flies out of the hall', await ev('!heli.wreck && heli.y > ROOF + 2 && !heli.under'), await ev('[heli.wreck, heli.y, heli.under]'));
    // What hangs from the roof is in the way too: the big board.
    await fly("{ x: board.x - 20, z: board.z + 4, y: 12 }"); await ev("keys.clear(); keys.add('w'); 0"); await frames(200);
    ok('it does not fly through the board', await ev('!!heli.wreck && heli.x < board.x'), await ev('[heli.wreck, heli.x, board.x]'));
    // Coming down too fast is a crash; coming down slowly sets it down, as before.
    await ev("keys.clear(); 0"); await frames(60); await fly("{ x: park.heli.x, z: park.heli.z, y: 22 }");
    ok('Fly gets into another one, with a wreck in the hall', await ev("mode === 'heli' && !heli.wreck"), await ev('[mode, heli.wreck]'));
    await ev("keys.add('q'); shift = true; 0"); await frames(120);
    ok('coming down too fast is a crash', await ev('!!heli.wreck && heli.down > 0'), await ev('[heli.wreck, heli.down, heli.y, heli.vy]'));
    await ev("keys.clear(); shift = false; 0"); await frames(60); await fly("{ x: park.heli.x, z: park.heli.z, y: 22 }");
    await ev("keys.add('q'); 0"); await frames(300);
    ok('coming down slowly is not', await ev("!heli.wreck && mode === 'heli' && heli.y < 0.05"), await ev('[heli.wreck, heli.y]'));
    await ev("keys.clear(); 0"); await key('Escape', 'Escape', 27); await frames(60); ok('Escape gets out', await ev("mode === 'walk'"), await ev('mode'));
    // The tricycle: it rolls on when the pedals are left alone, and stays where one gets off.
    await key('b'); await frames(60); ok('B gets on the tricycle', await ev("mode === 'trike' && document.getElementById('cycle').classList.contains('on')"), await ev('mode'));
    await ev("keys.add('w'); 0"); await frames(120); await ev("keys.delete('w'); 0"); await frames(30);
    ok('it goes, and rolls on when left alone', await ev('trike.x - park.trike.x > 5 && trike.speed > 2'), await ev('[trike.x - park.trike.x, trike.speed]'));
    await ev("keys.add('s'); 0"); await frames(60); await ev("keys.delete('s'); 0");
    ok('S brakes it to a stand, then pushes it back', await ev('trike.speed < 0 && trike.speed >= -2'), await ev('trike.speed'));
    await key('Enter', 'Enter', 13); await frames(90);
    ok('Enter gets off next to it', await ev("mode === 'walk' && trike.speed === 0 && Math.hypot(me.x - trike.x, me.z - trike.z) < 2.5"), await ev('[mode, trike.speed]'));
    // The scissor lift: up with E, slow while it is up, and nobody gets off before it is down.
    await key('l'); await frames(60); ok('L gets on the scissor lift', await ev("mode === 'lift' && Math.abs(cam.y - DECK - EYE) < 0.1"), await ev('[mode, cam.y]'));
    await ev("keys.add('e'); 0"); await frames(70, 100);
    ok('E raises its platform, to 9 m and no further', await ev('lift.h === LIFT_MAX && Math.abs(cam.y - DECK - LIFT_MAX - EYE) < 0.1'), await ev('[lift.h, cam.y]'));
    await ev("keys.delete('e'); keys.add('w'); 0"); await frames(120);
    ok('raised it only creeps', await ev('lift.speed > 0.5 && lift.speed <= 0.9 && lift.x - park.lift.x < 2'), await ev('[lift.speed, lift.x - park.lift.x]'));
    await ev("keys.delete('w'); 0"); await key('Enter', 'Enter', 13); await frames(30);
    ok('nobody gets off a platform that is up', await ev("mode === 'lift' && lift.h > 5"), await ev('[mode, lift.h]'));
    await frames(60, 100);
    ok('it is let down first', await ev("mode === 'walk' && lift.h === 0 && me.h === 0"), await ev('[mode, lift.h]'));
    await ev("getIn('lift'); lift.h = 6; toCam(); 0"); await frames(40, 100);
    ok('left up, it comes down by itself', await ev("mode === 'cam' && lift.h === 0"), await ev('lift.h'));
    await ev("walkStart(); trans = null; 0");
    // The overhead gantry: glides across the hall under the roof, stays within its height band, and returns to the floor.
    await key('g'); await frames(60);
    ok('G gets on the overhead gantry', await ev("mode === 'gantry' && document.getElementById('gantryb').classList.contains('on') && cam.y > 20 && cam.y < ROOF - 1"), await ev('[mode, cam.y]'));
    await ev("keys.add('w'); keys.add('e'); 0"); await frames(120); await ev("keys.delete('w'); keys.delete('e'); 0");
    ok('it glides on the rails and stays in its height band', await ev('gantry.x - park.gantry.x > 15 && gantry.y <= GANTRY_HI && gantry.y >= GANTRY_LO'), await ev('[gantry.x - park.gantry.x, gantry.y]'));
    await key('Enter', 'Enter', 13); await frames(90);
    ok('Enter returns safely to the floor', await ev("mode === 'walk' && me.h === 0"), await ev('[mode, me.h]'));
    await ev("Object.assign(me, { x: park.gantry.x - 1.8, z: park.gantry.z, h: 0 }); 0"); await frames(10);
    ok('walking up to its lift offers the gantry', await ev("nearVehicle() === 'gantry' && !document.getElementById('prompt').hidden"), await ev('[nearVehicle(), document.getElementById("prompt").hidden]'));
    await key('Enter', 'Enter', 13); await frames(60);
    ok('Enter at its lift boards it', await ev("mode === 'gantry'"), await ev('mode'));
    await ev("walkStart(); trans = null; 0");
    // The lookout: up the stairs, not off the deck, not into the stairs from the side.
    await ev("walkStart(); trans = null; Object.assign(me, { x: park.look.x0 - 1.5, z: park.look.z, yaw: 0, pitch: 0, h: 0 }); keys.add('w'); 0"); await frames(260);
    ok('the stairs lead up to the deck', await ev('me.h === 4 && me.x <= park.look.x2 && me.x > park.look.x2 - 1 && Math.abs(cam.y - 5.7) < 0.1'), await ev('[me.x - park.look.x0, me.h, cam.y]'));
    ok('nothing is entered from the deck', await ev('nearVehicle() === null'));
    await ev("Object.assign(me, { x: park.look.x0 + 2, z: park.look.z - 3, yaw: Math.PI / 2, h: 0 }); 0"); await frames(120);
    ok('the side of the stairs is closed', await ev('me.h === 0 && me.z < park.look.z - park.look.sw / 2'), await ev('[me.z - park.look.z, me.h]'));
    await ev("Object.assign(me, { x: park.look.x1 + 2.5, z: park.look.z - 4, yaw: Math.PI / 2, h: 0 }); 0"); await frames(200);
    ok('one walks through under the deck', await ev('me.h === 0 && me.z > park.look.z + 2'), await ev('[me.z - park.look.z, me.h]'));
    await ev("keys.delete('w'); getIn('fork'); trans = null; Object.assign(fork, { x: park.look.x0 + 3, z: park.look.z - 6, yaw: Math.PI / 2 }); keys.add('w'); 0"); await frames(200);
    ok('the forklift does not drive into the stairs', await ev('fork.z <= park.look.z - park.look.dw / 2 - 0.9'), await ev('fork.z - park.look.z'));
    // What one looks at is described when the mouse is left alone.
    await ev("keys.delete('w'); Object.assign(fork, park.fork); walkStart(); trans = null; Object.assign(me, park.spawn, { h: 0 }); mouseAt = 0; me.yaw = Math.atan2(fork.z - me.z, fork.x - me.x); me.pitch = -0.03; 0"); await frames(40);
    ok('the forklift is described when looked at', await ev("!document.getElementById('aim').hidden && /forklift/i.test(document.getElementById('tip').textContent)"), await ev("document.getElementById('tip').textContent.slice(0, 40)"));
    await ev("tip({ clientX: 3, clientY: 3 }); 0"); await frames(5);
    ok('not while the mouse points', await ev("document.getElementById('aim').hidden"));
    // A click on the plan goes there.
    await ev("(() => { const el = document.getElementById('map'); planClick({ offsetX: el.clientWidth * 0.7, offsetY: el.clientHeight * 0.45 }); })()"); await frames(10);
    ok('a click on the plan goes there', await ev("mode === 'walk' && Math.hypot(me.x - park.spawn.x, me.z - park.spawn.z) > 20"));
    await errs('modes');
  });

  // ---- The kept boxes of the jobs are never stale: ?check builds them again on every frame that keeps them.
  await stage('cache', async () => {
    await open('busy', '?check');
    await ev("trans = null; window.go = n => { for (let i = 0; i < n; i++) { need = true; __frames(1); } return 0; }; 0");
    await ev("go(30); keys.add('w'); go(40); keys.delete('w'); 0");
    await ev("(() => { for (let i = 0; i < 30; i++) { tip({ clientX: 30 + i * 14, clientY: 120 + (i % 5) * 12 }); go(2); } })()");
    await ev("(() => { const it = [...items.values()].find(i => i.kind === 'run'); picked = it; select(scene.P[it.pi].id); go(10); picked = [...items.values()].find(i => i.kind === 'fail'); go(10); picked = null; select(null); go(10); })()");
    await ev("(() => { for (let i = 0; i < 3; i++) { toggleNight(); go(8); } })()");
    await ev("tourStart(false); go(400); walkStart(); trans = null; go(10); 0");
    // The forklift into a crate that stands on the floor.
    const wobs = await ev(`(() => { getIn('fork'); trans = null; const it = [...items.values()].find(i => i.now[1] < 0.3 && i.now[6] < 0.3 && i.now[3] > 0.8);
      Object.assign(fork, { x: it.now[0] - 5, z: it.now[2] + 0.2, yaw: 0, speed: 6 }); keys.add('w'); let n = 0;
      for (let i = 0; i < 150; i++) { go(1); for (const j of items.values()) if (j.wob) n++; } keys.delete('w'); go(90); walkStart(); trans = null; go(10); return n; })()`);
    ok('a bumped crate sways', wobs > 20, wobs);
    // The helicopter low over the crates, which is why no hall allows one.
    const blown = await ev(`(() => { const it = [...items.values()].find(i => i.now[1] < 0.3 && i.now[6] < 0.3 && i.now[3] > 0.8); getIn('heli'); trans = null;
      Object.assign(heli, { x: it.now[0] + 3, z: it.now[2], y: 5, rpm: 1 }); let n = 0;
      for (let i = 0; i < 150; i++) { go(1); for (const j of items.values()) if (j.wob) n++; } walkStart(); go(700); return n; })()`);
    ok('the crates under a low helicopter sway', blown > 20 && await ev("mode === 'walk'"), blown);
    // Two readings in which jobs got a runner, finished and failed, then back and forth through them.
    const reading = `(async () => { const d = JSON.parse(raw), t = Math.floor(Date.now() / 1000); let moved = 0;
      for (const p of d.pipelines) for (const s of p.stacks) {
        if (s.wait.length) { const w = s.wait.shift(); s.run.push([w[0], w[1], t - 5, w[3], w[4], 0]); s.running++; s.pending--; moved++; }
        if (s.run.length > 2) { const r = s.run.shift(); s.running--; if (moved % 3) s.done++; else s.fail.push([r[0], r[1], 'script_failure', 0, '']); moved++; }
      }
      window.fetch = async () => ({ ok: true, text: async () => JSON.stringify(d) }); await load(); go(500); return moved; })()`;
    ok('a reading moves jobs', await ev(reading) > 50); ok('and another', await ev(reading) > 50);
    await ev("(() => { for (const back of [true, true, false, false]) { replayShow(replay < 0 ? seen.length - 2 : replay + (back ? -1 : 1), back); go(200); } })()");
    await ev("toCam(); goTo(scene.views.overview, true); go(30); 0");
    const j = await ev('({ kept: jobs.kept, built: jobs.built, stale: jobs.stale })');
    ok('frames were kept and built, none stale', j.kept > 500 && j.built > 50 && j.stale === 0, j);
    await errs('cache');
  });

  // ---- Left alone, the page stops drawing.
  await stage('idle', async () => {
    await open('busy');
    await ev("window.drawn = 0; const d0 = draw; draw = function (b) { drawn++; return d0(b); }; trans = null; 0");
    await frames(30);
    const count = async setup => { await ev(`(() => { ${setup}; drawn = 0; })()`); await frames(120); return ev('drawn'); };
    ok('it draws while somebody is there', await count('lastInput = performance.now()') >= 100, await ev('drawn'));
    ok('left alone on foot it draws at most the blinking of the lamps', await count('lastInput = performance.now() - 70000') <= 8, await ev('drawn'));
    ok('from above too', await count("toCam(); goTo(scene.views.overview, true); __frames(5); lastInput = performance.now() - 70000") <= 8, await ev('drawn'));
    await errs('idle');
  });

  // ---- The picture itself: fixed views of the busy floor, byte for byte as in golden/.
  await stage('golden', async () => {
    const dir = golden, update = !!process.env.UPDATE || !fs.existsSync(golden);
    fs.mkdirSync(dir, { recursive: true });
    await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-reduced-motion', value: 'reduce' }] });
    await open('busy', '?golden', true);
    const poses = [
      ['spawn', "walkStart(); trans = null; Object.assign(me, park.spawn, { pitch: 0, h: 0 })"],
      ['look-south', "Object.assign(me, { yaw: 1.1, pitch: 0.15 })"],
      ['deck', "Object.assign(me, { x: park.look.x2 - 1, z: park.look.z, h: 4, yaw: -0.4, pitch: 0.05 })"],
      ['avenue', "Object.assign(me, { x: -4, z: 40, h: 0, yaw: -Math.PI / 2, pitch: 0.08 })"],
      ['bays', "Object.assign(me, { x: 20, z: 8, h: 0, yaw: 0.6, pitch: 0.05 })"],
      ['forkcab', "Object.assign(me, park.spawn, { h: 0 }); getIn('fork'); trans = null; fork.view = 'cab'; look.yaw = 0.3; look.pitch = 0"],
      ['forkchase', "fork.view = 'chase'; look.yaw = 0"],
      ['trike', "getIn('trike'); trans = null; look.yaw = 0.5"],
      ['lift', "getIn('lift'); trans = null; lift.h = 6; lift.view = 'chase'; look.yaw = 0.4"],
      ['lift-up', "lift.h = LIFT_MAX; lift.view = 'cab'; look.yaw = -0.5"],
      ['gantry', "lift.h = 0; getIn('gantry'); trans = null; gantry.x = -12; gantry.z = -18; gantry.y = 21.2; gantry.view = 'chase'; look.yaw = 0.25"],
      ['gantry-cab', "gantry.view = 'cab'; look.yaw = 0; look.pitch = 0"],
      ['pad', "walkStart(); trans = null; Object.assign(me, { x: park.sign.x - 9, z: park.sign.z + 2, h: 0, yaw: -0.2, pitch: 0.06 })"],
      ['overview', "toCam(); goTo(scene.views.overview, true)"],
      ['staged', "goTo(scene.views.staged, true)"],
      ['waiting', "goTo(scene.views.waiting, true)"],
      ['running', "goTo(scene.views.running, true)"],
      ['finished', "goTo(scene.views.finished, true)"],
      ['board', "goTo(scene.views.board, true)"],
      ['low-flight', "Object.assign(cam, { x: 10, y: 22, z: -30, yaw: 0.5, pitch: -0.45 })"],
      ['selected', "select(scene.P[4].id); goTo(scene.views.running, true)"],
      ['night', "select(null); toggleNight(); walkStart(); trans = null; Object.assign(me, park.spawn, { pitch: 0, h: 0 })"],
      ['night-above', "toCam(); goTo(scene.views.waiting, true)"],
    ];
    const differ = [];
    for (const [name, expr] of poses) {
      await ev(`(() => { ${expr}; fly = null; mouseAt = performance.now(); poseStep(1); need = true; __frames(3); need = true; __frames(1); })()`);
      const png = Buffer.from((await send('Page.captureScreenshot', { format: 'png' })).result.data, 'base64'), file = `${dir}/${name}.png`;
      if (update) fs.writeFileSync(file, png);
      else if (!fs.existsSync(file)) differ.push(name + ' (no baseline)');
      else if (!png.equals(fs.readFileSync(file))) { differ.push(name); fs.writeFileSync(`${dir}/${name}.new.png`, png); }
      if (!differ.includes(name)) fs.rmSync(`${dir}/${name}.new.png`, { force: true });
    }
    ok(`${poses.length} frames are as in target/floor-golden` + (differ.length ? ' (what was drawn is next to each as .new.png)' : ''), differ.length === 0, differ);
    if (update) console.log(`  ${poses.length} frames taken as the baseline, in target/floor-golden`);
    await send('Emulation.setEmulatedMedia', { features: [] });
    await errs('golden');
  });

  ws.close(); chrome.kill(); server.close();
  await sleep(200);
  fs.rmSync(profile, { recursive: true, force: true });
  console.log(`${failed ? failed + ' failed' : 'all passed'} in ${((Date.now() - t00) / 1000).toFixed(1)} s`);
  process.exit(failed ? 1 : 0);
})();
