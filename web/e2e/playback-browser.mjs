#!/usr/bin/env node
/** Real media acceptance against the disposable TestApp manifest; no media mocks.
 * node e2e/playback-browser.mjs /tmp/<acceptance-run>/ready.json
 * Requires the isolated Vite server on PLAYBACK_UI_URL (default :3003).
 */
import assert from 'node:assert/strict';
import { readFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { chromium, expect } from '@playwright/test';

const manifestPath = resolve(process.argv[2] ?? '');
const fixture = JSON.parse(readFileSync(manifestPath, 'utf8'));
assert.equal(fixture.version, 1);
const base = process.env.PLAYBACK_UI_URL ?? 'http://127.0.0.1:3003';
assert(['127.0.0.1', 'localhost'].includes(new URL(base).hostname), 'Disposable local server only');
const out = resolve(dirname(manifestPath), 'browser');
mkdirSync(out, { recursive: true });
const results = [];
const selectedCases = process.env.PLAYBACK_CASE ? new RegExp(process.env.PLAYBACK_CASE) : null;
// An already provisioned Chromium other than Playwright's default build (never downloaded here).
const executablePath = process.env.PLAYBACK_CHROMIUM_PATH || undefined;
const browser = await chromium.launch({ headless: true, executablePath, args: ['--no-sandbox', '--autoplay-policy=no-user-gesture-required'] });
let page;
let pageErrors = [];
async function gql(query, variables = {}) {
  const response = await page.request.post(`${base}/graphql`, { headers: { Origin: base }, data: { query, variables } });
  assert.equal(response.status(), 200);
  const body = await response.json();
  assert(!body.errors, JSON.stringify(body.errors));
  return body.data;
}
async function login(viewport, options = {}, on = browser, { trace = true } = {}) {
  const context = await on.newContext({ viewport, ...options });
  if (trace) await context.tracing.start({ screenshots: true, snapshots: true });
  page = await context.newPage();
  pageErrors = [];
  page.on('pageerror', (error) => pageErrors.push(String(error.stack ?? error)));
  page.setDefaultTimeout(15000);
  const data = await gql('mutation($input:LoginInput!){login(input:$input){success error}}', { input: { usernameOrEmail: fixture.credentials.email, password: fixture.credentials.password } });
  assert.equal(data.login.success, true, data.login.error);
  return context;
}
async function check(name, run) {
  if (selectedCases && !selectedCases.test(name)) return;
  const errorCount = pageErrors.length;
  const started = Date.now();
  try {
    const detail = await run();
    assert.equal(pageErrors.length, errorCount, pageErrors.slice(errorCount).join('\n'));
    results.push({ name, passed: true, elapsedMs: Date.now() - started, detail });
    console.log(`PASS ${name}`);
  } catch (error) {
    await page.screenshot({ path: resolve(out, `${name.replaceAll(/[^a-z0-9]/gi, '-')}-failure.png`), fullPage: true }).catch(() => {});
    results.push({ name, passed: false, elapsedMs: Date.now() - started, error: String(error.stack ?? error) });
    console.log(`FAIL ${name}: ${error.message}`);
  }
  writeFileSync(resolve(out, 'results.json'), JSON.stringify({ qualification: 'Real Chromium media decode and API persistence; physical devices remain separate', results }, null, 2));
}
async function wake() { await page.mouse.move(90, 100); await page.mouse.move(120, 110); }
async function open(path) {
  await page.goto(`${base}${path}`, { waitUntil: 'domcontentloaded' });
  // A document load is not session readiness. Wait for the real authenticated
  // shell before mutating a fixture or starting another full-page navigation.
  await expect(page.getByRole('button', { name: /^Account\b/ })).toBeVisible({ timeout: 30000 });
}
async function decoded(selector = 'video') {
  await page.waitForFunction((tag) => {
    const media = document.querySelector(tag);
    return media && media.readyState >= 3 && !media.paused && media.currentTime > 0.25 && (tag !== 'video' || media.getVideoPlaybackQuality().totalVideoFrames > 0);
  }, selector, { timeout: 30000 });
  return page.locator(selector).evaluate((m) => ({ position: m.currentTime, duration: m.duration, paused: m.paused, readyState: m.readyState, src: m.currentSrc, frames: m instanceof HTMLVideoElement ? m.getVideoPlaybackQuality().totalVideoFrames : undefined }));
}
async function movie(kind) {
  await open(`/movies/${fixture.movies[kind].id}`);
  await page.getByRole('button', { name: /^(Play|Resume\b)/ }).first().click();
  await expect(page).toHaveURL(/\/watch\//);
}
async function progressRows(fileId) {
  return (await gql('query($where:PlaybackProgressWhereInput!){playbackProgresses(where:$where,page:{limit:100,offset:0}){edges{node{id mediaFileId currentPosition duration isWatched}}}}', { where: { mediaFileId: { eq: fileId }, userId: { eq: fixture.ownerId } } })).playbackProgresses.edges.map((e) => e.node);
}
async function seedPosition(fileId, position, duration) {
  const rows = await progressRows(fileId);
  for (const row of rows) await gql('mutation($id:String!){deletePlaybackProgress(id:$id){success error}}', { id: row.id });
  const data = await gql('mutation($input:CreatePlaybackProgressInput!){createPlaybackProgress(input:$input){success error}}', { input: { userId: fixture.ownerId, mediaFileId: fileId, currentPosition: position, duration, progressPercent: position / duration * 100, isWatched: false } });
  assert(data.createPlaybackProgress.success, data.createPlaybackProgress.error);
}

/** Whether the burn-in fixture's white box is drawn in the frame on screen now (canvas read). */
async function boxShown() {
  return page.locator('video').evaluate((media) => {
    const canvas = document.createElement('canvas');
    canvas.width = media.videoWidth; canvas.height = media.videoHeight;
    const context = canvas.getContext('2d');
    context.drawImage(media, 0, 0);
    // The box is 200x40 at (60,120) of 320x180; sample its middle.
    const x = Math.round(media.videoWidth * 70 / 320), y = Math.round(media.videoHeight * 125 / 180);
    const data = context.getImageData(x, y, Math.round(media.videoWidth * 180 / 320), Math.round(media.videoHeight * 30 / 180)).data;
    let sum = 0;
    for (let i = 0; i < data.length; i += 4) sum += (data[i] + data[i + 1] + data[i + 2]) / 3;
    return sum / (data.length / 4) > 200;
  });
}
const videoState = () => page.locator('video').evaluate((m) => ({ position: m.currentTime, paused: m.paused, readyState: m.readyState, duration: m.duration, ended: m.ended, src: m.currentSrc }));
async function pauseAt(seconds) {
  await wake();
  await page.getByRole('button', { name: 'Pause', exact: true }).click();
  const seek = page.getByRole('slider', { name: 'Seek', exact: true });
  await seek.focus(); await seek.press('Home');
  for (let at = 0; at < seconds; at += 5) await seek.press('ArrowRight');
  await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime)).toBeGreaterThan(seconds - 0.5);
  await expect.poll(() => page.locator('video').evaluate((m) => m.paused)).toBe(true);
}
async function openCaptionsSubmenu() {
  await wake();
  // Wait for subtitle tracks to finish loading so Glass's Settings menu does not re-render mid-open.
  await expect(page.getByRole('button', { name: 'Captions', exact: true })).toBeVisible({ timeout: 15000 });
  await page.getByRole('button', { name: 'Settings', exact: true }).click();
  const captionsTrigger = page.getByRole('menuitem', { name: 'Captions', exact: true });
  await expect(captionsTrigger).toBeVisible();
  await captionsTrigger.focus();
  await page.keyboard.press('ArrowRight');
}
async function selectCaption(matcher) {
  await openCaptionsSubmenu();
  const item = typeof matcher === 'string'
    ? page.getByRole('menuitemradio', { name: matcher, exact: true })
    : page.getByRole('menuitemradio').filter({ hasText: matcher }).first();
  await expect(item).toBeVisible();
  await item.focus();
  await page.keyboard.press('Enter');
  await page.keyboard.press('Escape');
}
async function chooseBurn(label) {
  await wake();
  const trigger = page.getByRole('button', { name: 'Subtitle options', exact: true });
  await trigger.click();
  const group = page.getByRole('group', { name: 'Burned-in subtitles' }).or(page.getByRole('radiogroup', { name: 'Burned-in subtitles' }));
  const item = label === 'None' ? group.getByRole('menuitemradio', { name: 'None', exact: true }) : group.getByRole('menuitemradio').filter({ hasNotText: /^None$/ }).first();
  await item.click();
  return trigger;
}

try {
  let context = await login({ width: 1440, height: 900 });
  for (const kind of ['direct', 'remux', 'transcode']) await check(`${kind} real video decode and keyboard seek`, async () => {
    await movie(kind);
    const before = await decoded();
    await wake();
    await page.getByRole('button', { name: 'Pause', exact: true }).click();
    const seek = page.getByRole('slider', { name: 'Seek', exact: true });
    await seek.focus(); await seek.press('Home'); await seek.press('ArrowRight'); await seek.press('ArrowRight');
    await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime)).toBeGreaterThan(9.5);
    await expect.poll(() => page.locator('video').evaluate((m) => m.paused)).toBe(true);
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    const after = await decoded();
    await page.screenshot({ path: resolve(out, `${kind}-desktop.png`) });
    return { before, after };
  });
  await check('subtitles and paused audio language replacement', async () => {
    await movie('direct'); await decoded(); await wake();
    await page.getByRole('button', { name: 'Pause', exact: true }).click();
    await expect.poll(() => page.locator('video').evaluate((m) => m.paused)).toBe(true);
    await selectCaption(/eng|English/i);
    await page.getByRole('slider', { name: 'Seek', exact: true }).press('Home');
    await page.getByRole('slider', { name: 'Seek', exact: true }).press('ArrowRight');
    await expect.poll(() => page.locator('video').evaluate((m) => Array.from(m.textTracks).some((t) => t.mode !== 'disabled' && Array.from(t.activeCues ?? []).some((c) => c.text.includes('Acceptance caption'))))).toBe(true);
    await expect(page.locator('.fa-media-cues')).toContainText('Acceptance caption');
    await page.screenshot({ path: resolve(out, 'subtitles-desktop.png') });
    await selectCaption('Off');
    await expect.poll(() => page.locator('video').evaluate((m) => Array.from(m.textTracks).every((t) => t.mode === 'disabled'))).toBe(true);
    await wake();
    await page.getByRole('button', { name: 'Audio track', exact: true }).click();
    const languageResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.direct.mediaFileId}/info?audioStream=2`));
    await page.getByRole('menuitemradio').filter({ hasText: /fra|French/i }).first().click();
    assert.equal((await languageResponse).status(), 200);
    await expect.poll(() => page.locator('video').evaluate((m) => m.readyState)).toBeGreaterThanOrEqual(3);
    await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime)).toBeGreaterThan(4.5);
    assert(await page.locator('video').evaluate((m) => m.paused), 'Changing language must preserve pause');
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    return decoded();
  });
  for (const kind of ['direct', 'transcode']) await check(`paused ${kind} subtitle offset and track reattachment keeps pause and position`, async () => {
    const target = fixture.movies[kind];
    await movie(kind); await decoded();
    await pauseAt(5);
    await selectCaption(/eng|English/i);
    await expect.poll(() => page.locator('video').evaluate((m) => Array.from(m.textTracks).some((t) => t.mode !== 'disabled' && Array.from(t.activeCues ?? []).some((c) => c.text.includes('Acceptance caption'))))).toBe(true);
    await expect(page.locator('.fa-media-cues')).toContainText('Acceptance caption');
    // Adjust subtitle timing offset while paused -> track URLs change and trigger controller re-attach.
    const offsetResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${target.mediaFileId}/subtitles/`) && r.url().includes('offsetMs=-250'));
    await wake();
    await page.getByRole('button', { name: 'Subtitle options', exact: true }).click();
    await page.getByRole('menuitem', { name: /Earlier by/ }).click();
    assert.equal((await offsetResponse).status(), 200);
    await page.keyboard.press('Escape');
    await expect.poll(() => page.locator('video').evaluate((m) => m.readyState), { timeout: 30000 }).toBeGreaterThanOrEqual(2);
    await page.waitForTimeout(1500);
    const afterOffset = await videoState();
    assert(afterOffset.paused, `${kind}: subtitle timing offset reattach must stay paused`);
    assert(afterOffset.position > 4.2 && afterOffset.position < 7.5, `${kind}: position after offset ${afterOffset.position}`);
    await expect(page.locator('.fa-media-cues')).toContainText('Acceptance caption');
    // Background subtitle addition via GraphQL (simulating a scan/download) also re-attaches while paused.
    const created = await gql('mutation($input:CreateSubtitleInput!){createSubtitle(input:$input){success error subtitle{id}}}', {
      input: {
        mediaFileId: target.mediaFileId,
        sourceType: 'sidecar',
        filePath: target.sidecarSubtitlePath,
        codec: 'subrip',
        language: 'spa',
        title: 'Spanish scan subtitle',
        isDefault: false,
        isForced: false,
        isHearingImpaired: false,
      },
    });
    assert.equal(created.createSubtitle.success, true, created.createSubtitle.error);
    try {
      await openCaptionsSubmenu();
      await expect(page.getByRole('menuitemradio').filter({ hasText: /Spanish|spa/i }).first()).toBeVisible({ timeout: 15000 });
      await page.keyboard.press('Escape');
      await page.keyboard.press('Escape');
      await page.waitForTimeout(1500);
      const afterScan = await videoState();
      assert(afterScan.paused, `${kind}: background subtitle addition must stay paused`);
      assert(afterScan.position > 4.2 && afterScan.position < 7.5, `${kind}: position after scan ${afterScan.position}`);
      await wake();
      await page.getByRole('button', { name: 'Play', exact: true }).click();
      return { afterOffset, afterScan, playing: await decoded() };
    } finally {
      await gql('mutation($id:String!){deleteSubtitle(id:$id){success error}}', { id: created.createSubtitle.subtitle.id });
    }
  });
  await check('slow seek recovers automatically after transient 503 Retry-After', async () => {
    const fileId = fixture.movies.transcode.mediaFileId;
    const pattern = `**/api/media/${fileId}/hls/seg_004.ts*`;
    let seeked = false;
    let attemptsAfterSeek = 0;
    const statuses = [];
    const onResponse = (r) => { if (r.url().includes(`/api/media/${fileId}/hls/seg_004.ts`)) statuses.push(r.status()); };
    page.on('response', onResponse);
    await page.route(pattern, async (route) => {
      if (!seeked) {
        await route.fulfill({ status: 503, headers: { 'Retry-After': '1', 'Cache-Control': 'no-store' }, body: '' });
        return;
      }
      attemptsAfterSeek += 1;
      // 4 consecutive 503s exceed hls.js's internal retries (initial + 2) so useMediaSource's Retry-After recovery runs.
      if (attemptsAfterSeek <= 4) {
        await route.fulfill({ status: 503, headers: { 'Retry-After': '1', 'Cache-Control': 'no-store' }, body: '' });
        return;
      }
      await route.continue();
    });
    try {
      await open('/');
      await seedPosition(fileId, 0, 30);
      await movie('transcode'); await decoded();
      await wake();
      await page.getByRole('button', { name: 'Pause', exact: true }).click();
      const seek = page.getByRole('slider', { name: 'Seek', exact: true });
      await seek.focus(); await seek.press('Home');
      for (let i = 0; i < 5; i += 1) await seek.press('ArrowRight');
      seeked = true;
      await expect.poll(() => statuses.includes(200), { timeout: 60000 }).toBe(true);
      await expect.poll(() => page.locator('video').evaluate((m) => m.readyState), { timeout: 30000 }).toBeGreaterThanOrEqual(2);
      await page.waitForTimeout(1000);
      const recovered = await videoState();
      assert(recovered.paused, 'paused seek recovering after 503 must stay paused');
      assert(recovered.position >= 24, `seek target ${recovered.position}`);
      assert(statuses.filter((code) => code === 503).length >= 4, `expected 503s before recovery: ${JSON.stringify(statuses)}`);
      await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toHaveCount(0);
      await wake();
      await page.getByRole('button', { name: 'Play', exact: true }).click();
      const playing = await decoded();
      assert(playing.position >= 24, `played at ${playing.position}`);
      return { attemptsAfterSeek, statuses, recovered, playing };
    } finally {
      await page.unroute(pattern);
      page.off('response', onResponse);
    }
  });
  await check('streamed transcode paused audio change keeps pause and position', async () => {
    await movie('transcode'); await decoded();
    await pauseAt(10);
    await wake();
    await page.getByRole('button', { name: 'Audio track', exact: true }).click();
    const languageResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.transcode.mediaFileId}/info?audioStream=`));
    await page.getByRole('menuitemradio').filter({ hasText: /fra|French|Audio 2/i }).first().click();
    const response = await languageResponse;
    assert.equal(response.status(), 200);
    assert.equal((await response.json()).transcode_decision, 'transcode');
    await expect.poll(() => page.locator('video').evaluate((m) => m.readyState)).toBeGreaterThanOrEqual(2);
    const paused = await videoState();
    assert(paused.paused, 'Changing language on a streamed transcode must preserve pause');
    assert(paused.position > 9.5 && paused.position < 12, `position ${paused.position}`);
    await wake();
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    return { paused, playing: await decoded() };
  });
  await check('paused burn-in selection draws the subtitle where it is paused, then plays', async () => {
    await movie('burn'); await decoded();
    await pauseAt(10);
    const before = await boxShown();
    const info = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.burn.mediaFileId}/info?burnSubtitle=`));
    const trigger = await chooseBurn();
    assert.equal((await info).status(), 200);
    // Focus goes back to the menu's button, not to the page.
    await expect(trigger).toBeFocused();
    await expect.poll(() => page.locator('video').evaluate((m) => m.readyState), { timeout: 45000 }).toBeGreaterThanOrEqual(2);
    await expect.poll(boxShown, { timeout: 15000 }).toBe(true);
    const paused = await videoState();
    assert(paused.paused, 'Burning a subtitle in must preserve pause');
    assert(paused.position > 9.5 && paused.position < 12, `position ${paused.position}`);
    assert(paused.src.startsWith('blob:'), 'burned-in variant plays through hls.js');
    await page.screenshot({ path: resolve(out, 'burn-in-paused-desktop.png') });
    await wake();
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    const playing = await decoded();
    // Seek into the middle of the long cue (from 9 s to 20 s): drawn after an on-demand restart.
    const seek = page.getByRole('slider', { name: 'Seek', exact: true });
    await seek.focus(); await seek.press('Home');
    for (let i = 0; i < 3; i += 1) await seek.press('ArrowRight');
    await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime), { timeout: 45000 }).toBeGreaterThan(15.2);
    await expect.poll(boxShown, { timeout: 15000 }).toBe(true);
    // Turning it off goes back to the plain stream, still playing.
    await chooseBurn('None');
    await expect.poll(() => page.locator('video').evaluate((m) => !m.paused && m.readyState >= 3), { timeout: 45000 }).toBe(true);
    return { before, paused, playing };
  });
  await check('burn-in with an unknown length plays to the end of the stream', async () => {
    const infoResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.burnUnknown.mediaFileId}/info`) && !r.url().includes('burnSubtitle'));
    await movie('burnUnknown');
    assert.equal((await (await infoResponse).json()).duration, 0);
    await decoded();
    const info = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.burnUnknown.mediaFileId}/info?burnSubtitle=`));
    await chooseBurn();
    const burnInfo = await info;
    assert.equal(burnInfo.status(), 200, 'an unknown length must not refuse burn-in');
    const played = await decoded();
    // The growing playlist ends with the file; then its length is known and the end is reachable.
    await expect.poll(() => page.locator('video').evaluate((m) => m.duration), { timeout: 90000 }).toBeGreaterThan(35);
    const seek = page.getByRole('slider', { name: 'Seek', exact: true });
    await seek.focus(); await seek.press('Home');
    for (let i = 0; i < 6; i += 1) await seek.press('ArrowRight');
    await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime), { timeout: 30000 }).toBeGreaterThan(31.2);
    await expect.poll(boxShown, { timeout: 15000 }).toBe(true);
    await expect.poll(() => page.locator('video').evaluate((m) => m.ended), { timeout: 30000 }).toBe(true);
    await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toHaveCount(0);
    return { played, end: await videoState() };
  });
  await check('streamed transcode progress resume starts at the saved position', async () => {
    await open('/');
    await seedPosition(fixture.movies.transcode.mediaFileId, 15, 30);
    await movie('transcode');
    const playing = await decoded();
    assert(playing.position >= 14.5, `resumed at ${playing.position}`);
    return playing;
  });
  await check('direct play seeks with byte ranges', async () => {
    const ranges = [];
    page.on('response', (r) => { if (r.url().includes(`/api/media/${fixture.movies.direct.mediaFileId}/stream`)) ranges.push({ status: r.status(), range: r.request().headers().range ?? null }); });
    await movie('direct'); await decoded();
    const seek = page.getByRole('slider', { name: 'Seek', exact: true });
    await wake(); await seek.focus(); await seek.press('End'); await seek.press('ArrowLeft'); await seek.press('ArrowLeft');
    await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime)).toBeGreaterThan(19);
    assert(ranges.some((r) => r.status === 206), JSON.stringify(ranges));
    return { ranges };
  });
  await check('slow packaged resume waits at the saved position, then plays from it', async () => {
    const slow = fixture.movies.slow;
    await open('/');
    await seedPosition(slow.mediaFileId, 36, 48);
    const started = Date.now();
    const requests = [];
    const onResponse = (r) => { if (r.url().includes(`/api/media/${slow.mediaFileId}/hls/`)) requests.push({ at: Date.now() - started, status: r.status(), url: r.url().replace(/^.*\/hls\//, '').replace(/\?.*$/, '') }); };
    page.on('response', onResponse);
    const lowest = [];
    const watcher = setInterval(async () => { try { const rows = await progressRows(slow.mediaFileId); if (rows[0]) lowest.push(rows[0].currentPosition); } catch {} }, 2000);
    try {
      await movie('slow');
      // Packaging reads the source at playback speed: segment 6 (36 s) is far off.
      await expect(page.getByRole('status').filter({ hasText: 'Preparing this part of the file' })).toBeVisible({ timeout: 30000 });
      const waiting = { ...(await videoState()), afterMs: Date.now() - started };
      const playing = await (async () => {
        await page.waitForFunction(() => { const m = document.querySelector('video'); return m && !m.paused && m.readyState >= 3 && m.currentTime > 36.25; }, null, { timeout: 120000, polling: 500 });
        return { ...(await videoState()), afterMs: Date.now() - started };
      })();
      const segments = requests.filter((r) => r.url.startsWith('seg_'));
      assert(segments.length > 0 && segments.every((r) => Number(r.url.slice(4, 7)) >= 6), `segments before the resume point were fetched: ${JSON.stringify(segments)}`);
      assert(lowest.every((position) => position >= 35), `progress regressed while waiting: ${lowest}`);
      await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toHaveCount(0);
      return { waiting, playing, progress: lowest, requests: requests.slice(0, 40) };
    } finally { clearInterval(watcher); page.off('response', onResponse); }
  });
  await check('paused language change beyond the packaged part keeps pause and position', async () => {
    const slow = fixture.movies.slow;
    await open('/');
    await seedPosition(slow.mediaFileId, 30, 48);
    await movie('slow');
    await page.waitForFunction(() => { const m = document.querySelector('video'); return m && !m.paused && m.readyState >= 3 && m.currentTime > 30.25; }, null, { timeout: 120000, polling: 500 });
    await wake();
    await page.getByRole('button', { name: 'Pause', exact: true }).click();
    await expect.poll(() => page.locator('video').evaluate((m) => m.paused)).toBe(true);
    const at = await page.locator('video').evaluate((m) => m.currentTime);
    await wake();
    await page.getByRole('button', { name: 'Audio track', exact: true }).click();
    const started = Date.now();
    const languageResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${slow.mediaFileId}/info?audioStream=`));
    await page.getByRole('menuitemradio').filter({ hasText: /fra|French/i }).first().click();
    assert.equal((await languageResponse).status(), 200);
    // The new language is packaged from the start, slowly: it waits, paused, at the same place.
    await expect(page.getByRole('status').filter({ hasText: 'Preparing this part of the file' })).toBeVisible({ timeout: 30000 });
    await page.waitForFunction(() => { const m = document.querySelector('video'); return m && m.readyState >= 2 && m.src; }, null, { timeout: 120000, polling: 500 });
    await page.waitForTimeout(1500);
    const ready = { ...(await videoState()), afterMs: Date.now() - started };
    assert(ready.paused, 'A language change while paused must stay paused once ready');
    assert(Math.abs(ready.position - at) < 1, `position ${ready.position}, paused at ${at}`);
    await wake();
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    const playing = await decoded();
    assert(playing.position >= at, `played from ${playing.position}`);
    return { at, ready, playing };
  });
  await check('episode Home resume identity and natural next', async () => {
    await open('/');
    const [first, second] = fixture.show.episodes;
    await seedPosition(first.mediaFileId, 9, 30);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await expect(page.getByRole('button', { name: /^Account\b/ })).toBeVisible({ timeout: 30000 });
    await page.getByRole('button', { name: /Acceptance Show/ }).first().click();
    await expect(page).toHaveURL(new RegExp(`/watch/${first.mediaFileId}`));
    await decoded();
    assert(await page.locator('video').evaluate((m) => m.currentTime >= 8.5));
    await wake();
    await expect(page.getByRole('button', { name: /Next/ })).toBeVisible();
    await page.getByRole('slider', { name: 'Seek', exact: true }).press('End');
    await expect(page).toHaveURL(new RegExp(`/watch/${second.mediaFileId}`), { timeout: 20000 });
    await decoded();
    const data = await gql('query($where:PlaybackSessionWhereInput!){playbackSessions(where:$where,page:{limit:100,offset:0}){edges{node{mediaFileId episodeId currentPosition}}}}', { where: { userId: { eq: fixture.ownerId }, mediaFileId: { eq: first.mediaFileId } } });
    assert(data.playbackSessions.edges.some(({ node }) => node.episodeId === first.id));
    assert((await progressRows(first.mediaFileId)).some((row) => row.isWatched));
    return data.playbackSessions.edges;
  });
  await check('audio queue Next Previous and page navigation', async () => {
    await open(`/albums/${fixture.album.id}`);
    await page.getByRole('button', { name: /^(Play|Resume)$/, exact: true }).first().click();
    await decoded('audio');
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await expect.poll(() => page.locator('audio').evaluate((m) => m.currentSrc)).toContain(fixture.album.tracks[1].mediaFileId);
    await decoded('audio');
    await page.getByRole('button', { name: 'Previous', exact: true }).click();
    await expect.poll(() => page.locator('audio').evaluate((m) => m.currentSrc)).toContain(fixture.album.tracks[0].mediaFileId);
    await decoded('audio');
    await page.getByRole('link', { name: 'Home', exact: true }).first().click();
    return decoded('audio');
  });
  await check('audiobook resume and parent session identity', async () => {
    await open('/');
    await seedPosition(fixture.book.chapters[0].mediaFileId, 6, 12);
    await open(`/audiobooks/${fixture.book.id}`);
    await page.getByRole('button', { name: /^Resume/, exact: false }).first().click();
    await decoded('audio');
    assert(await page.locator('audio').evaluate((m) => m.currentTime >= 5.5));
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await expect.poll(() => page.locator('audio').evaluate((m) => m.currentSrc)).toContain(fixture.book.chapters[1].mediaFileId);
    const playing = await decoded('audio');
    assert(playing.position < 5, 'New chapter must not inherit old position');
    const data = await gql('query($where:PlaybackSessionWhereInput!){playbackSessions(where:$where,page:{limit:100,offset:0}){edges{node{mediaFileId audiobookId}}}}', { where: { userId: { eq: fixture.ownerId }, mediaFileId: { eq: fixture.book.chapters[0].mediaFileId } } });
    assert(data.playbackSessions.edges.some(({ node }) => node.audiobookId === fixture.book.id));
    return playing;
  });
  await check('rapid audio source replacement preserves file checkpoints', async () => {
    await open('/');
    const [a, b] = fixture.album.tracks;
    await seedPosition(a.mediaFileId, 2, 12);
    await seedPosition(b.mediaFileId, 7, 12);
    const pattern = `**/api/media/${b.mediaFileId}/info*`;
    let requested;
    const started = new Promise((resolve) => { requested = resolve; });
    await page.route(pattern, async (route) => {
      requested();
      await new Promise((resolve) => setTimeout(resolve, 700));
      await route.continue().catch(() => {}); // A source change legitimately aborts this request.
    });
    await open(`/albums/${fixture.album.id}`);
    await page.getByRole('button', { name: /^(Play|Resume)$/, exact: true }).first().click();
    await decoded('audio');
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await started;
    await page.getByRole('button', { name: 'Previous', exact: true }).click();
    await expect.poll(() => page.locator('audio').evaluate((m) => m.currentSrc)).toContain(a.mediaFileId);
    await decoded('audio');
    await page.getByRole('slider', { name: 'Seek', exact: true }).press('Home');
    await page.getByRole('slider', { name: 'Seek', exact: true }).press('ArrowRight');
    await page.getByRole('region', { name: 'Now playing' }).getByRole('button', { name: 'Pause', exact: true }).click();
    await expect.poll(async () => (await progressRows(a.mediaFileId))[0]?.currentPosition).toBeGreaterThanOrEqual(5);
    const aRows = await progressRows(a.mediaFileId);
    const bRows = await progressRows(b.mediaFileId);
    assert.equal(aRows.length, 1);
    assert.equal(bRows.length, 1);
    assert.equal(bRows[0].currentPosition, 7, 'Aborted B must keep its own checkpoint');
    await page.unroute(pattern);
    return { a: aRows, b: bRows };
  });
  await check('missing file actionable error', async () => {
    await movie('missing');
    await expect(page.getByRole('alert')).toBeVisible();
    await expect(page.getByRole('status')).toContainText(/missing|unavailable|not found/i);
    await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toBeVisible();
  });
  await check('source failure Retry recovers actual decode', async () => {
    const pattern = `**/api/media/${fixture.movies.direct.mediaFileId}/info*`;
    await page.route(pattern, (route) => route.fulfill({ status: 503, body: 'Acceptance temporary failure' }));
    await movie('direct');
    await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toBeVisible();
    await page.unroute(pattern);
    await page.getByRole('button', { name: /^Retry( playback)?$/ }).click();
    return decoded();
  });
  await check('casting empty state and focus return', async () => {
    await movie('direct'); await decoded(); await wake();
    const trigger = page.getByRole('button', { name: /^Cast( to a device)?$/ });
    await trigger.click();
    const dialog = page.getByRole('dialog', { name: /^Cast(ing)?$/ });
    await expect(dialog).toContainText('No receivers found');
    await expect(dialog.getByRole('button', { name: 'Start casting', exact: true })).toBeDisabled();
    await page.keyboard.press('Escape');
    await expect(trigger).toBeFocused();
  });
  await check('audio source failure and Retry recovers', async () => {
    const pattern = `**/api/media/${fixture.album.tracks[0].mediaFileId}/info*`;
    await page.route(pattern, (route) => route.fulfill({ status: 503, body: 'Acceptance temporary failure' }));
    await open(`/albums/${fixture.album.id}`);
    await page.getByRole('button', { name: /^(Play|Resume)$/, exact: true }).first().click();
    await expect(page.getByRole('alert')).toContainText(/unavailable|retry|failed/i);
    await page.unroute(pattern);
    await page.getByRole('button', { name: /^Retry( playback)?$/ }).click();
    return decoded('audio');
  });
  await check('persistent HLS segment failure terminates and Retry recovers', async () => {
    const pattern = `**/api/media/${fixture.movies.remux.mediaFileId}/hls/*.ts*`;
    await page.route(pattern, (route) => route.fulfill({ status: 404, body: 'Acceptance unavailable segment' }));
    await movie('remux');
    await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toBeVisible({ timeout: 70000 });
    await page.unroute(pattern);
    await page.getByRole('button', { name: /^Retry( playback)?$/ }).click();
    return decoded();
  });
  await context.tracing.stop({ path: resolve(out, 'desktop-trace.zip') });
  await context.close();
  {
    // A browser that refuses sound without a gesture: a fresh load of /watch has none.
    const strict = await chromium.launch({
      headless: true,
      executablePath,
      ignoreDefaultArgs: ['--mute-audio'],
      args: ['--no-sandbox', '--autoplay-policy=document-user-activation-required'],
    });
    try {
      // Do not start Playwright DOM-snapshot tracing on this context: snapshots run with userGesture:true in Chromium.
      context = await login({ width: 1440, height: 900 }, {}, strict, { trace: false });
      await check('autoplay refused leaves a focused, paused player with Play', async () => {
        await open('/');
        await seedPosition(fixture.movies.direct.mediaFileId, 0, 30);
        const infoResponse = page.waitForResponse((r) => r.url().includes(`/api/media/${fixture.movies.direct.mediaFileId}/info`));
        await page.goto(`${base}/watch/${fixture.movies.direct.mediaFileId}`, { waitUntil: 'domcontentloaded' });
        assert.equal((await infoResponse).status(), 200);
        // Wait passively before any Playwright evaluate/locator call (CDP Runtime.evaluate grants user activation in Chromium).
        await page.waitForTimeout(2500);
        const refused = await videoState();
        assert(refused.paused && refused.position < 0.5, JSON.stringify(refused));
        assert(await page.evaluate(() => document.activeElement?.tagName === 'VIDEO'), 'the picture takes focus for shortcuts');
        await expect(page.getByRole('alert')).toHaveCount(0);
        await expect(page.getByRole('button', { name: /^Retry( playback)?$/ })).toHaveCount(0);
        await wake();
        await expect(page.getByRole('button', { name: 'Play', exact: true })).toBeVisible();
        await page.getByRole('button', { name: 'Play', exact: true }).click();
        return { refused, playing: await decoded() };
      });
      await context.close();
    } finally { await strict.close(); }
  }
  for (const viewport of [{ width: 390, height: 844, mobile: true }, { width: 834, height: 1112, mobile: true }]) {
    const { mobile, ...size } = viewport;
    context = await login(size, mobile ? { isMobile: true, hasTouch: true, deviceScaleFactor: 2 } : {});
    await check(`${viewport.width}px touch streamed transcode decode and seek`, async () => {
      await movie('transcode'); await decoded();
      await page.getByRole('button', { name: 'Pause', exact: true }).tap();
      await expect.poll(() => page.locator('video').evaluate((m) => m.paused)).toBe(true);
      const seek = page.locator('.fa-media-seek');
      const box = await seek.boundingBox();
      await page.touchscreen.tap(box.x + box.width * 0.6, box.y + box.height / 2);
      await expect.poll(() => page.locator('video').evaluate((m) => m.currentTime), { timeout: 30000 }).toBeGreaterThan(12);
      assert(await page.locator('video').evaluate((m) => m.paused), 'a seek while paused stays paused');
      await page.getByRole('button', { name: 'Play', exact: true }).tap();
      return decoded();
    });
    await check(`${viewport.width}px decoded player controls fit`, async () => {
      await movie('direct'); await decoded(); await wake();
      for (const name of ['Seek', 'Captions', 'Audio track', 'Full screen']) {
        const control = name === 'Seek' ? page.getByRole('slider', { name, exact: true }) : page.getByRole('button', { name, exact: true });
        await expect(control).toBeVisible();
        const box = await control.boundingBox();
        assert(box.x >= 0 && box.x + box.width <= viewport.width + 1, `${name} outside viewport`);
      }
      await page.screenshot({ path: resolve(out, `player-${viewport.width}.png`) });
      return { viewport, overflow: await page.evaluate(() => document.documentElement.scrollWidth > innerWidth) };
    });
    await check(`${viewport.width}px audio sheet queue and transport`, async () => {
      await open(`/albums/${fixture.album.id}`);
      await page.getByRole('button', { name: /^(Play|Resume)$/, exact: true }).first().click();
      await decoded('audio');
      await page.getByRole('button', { name: 'Open now playing', exact: true }).click();
      const dialog = page.getByRole('dialog', { name: 'Now playing', exact: true });
      await expect(dialog).toBeVisible();
      await dialog.getByText('Acceptance Track 2', { exact: true }).click();
      await expect.poll(() => page.locator('audio').evaluate((m) => m.currentSrc)).toContain(fixture.album.tracks[1].mediaFileId);
      await decoded('audio');
      const pauseScope = viewport.width < 768 ? dialog : page.getByRole('region', { name: 'Now playing' });
      await pauseScope.getByRole('button', { name: 'Pause', exact: true }).click();
      await expect.poll(() => page.locator('audio').evaluate((m) => m.paused)).toBe(true);
      await page.screenshot({ path: resolve(out, `queue-${viewport.width}.png`) });
      await page.keyboard.press('Escape');
    });
    await context.tracing.stop({ path: resolve(out, `trace-${viewport.width}.zip`) });
    await context.close();
  }
} finally { await browser.close(); }
assert(results.length > 0, 'No playback acceptance cases matched');
assert(results.every((result) => result.passed), `${results.filter((r) => !r.passed).length} playback checks failed; see ${out}/results.json`);
