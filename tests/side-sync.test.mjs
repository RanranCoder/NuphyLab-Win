import test from 'node:test';
import assert from 'node:assert/strict';
import { fakeService, until } from './helpers/fake-service.mjs';

const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const art = Array(84).fill('#123456');

// Side-light ownership 1.2.59: the strip is a leased zone. Software-owned
// output mutes it through a verified side lease and releases it on stop;
// the retired frame-following side-sync writes must never come back.
test('connecting agent lighting mutes the side strip and never follows the frame', async t => {
  const s = await fakeService(t);
  await s.command({ op: 'settings', settings: { codexEnabled: true, codexLightMode: 'whole', brightness: 100 } });
  await until(s.state, v => v.playback.mode === 'agent', 'agent lighting did not start');
  const muted = await until(
    async () => (await s.operations()).filter(x => x.op === 'side').at(-1),
    op => op && op.color === '#000000' && op.brightness === 0,
    'agent lighting did not mute the side strip',
  );
  await wait(700);
  assert.equal((await s.operations()).filter(x => x.op === 'sideSync').length, 0, 'frame-following side writes are retired');
  await s.configure({ tasks: [{ id: 'a', status: 'running' }] });
  await wait(1200);
  const ops = (await s.operations()).filter(x => x.op === 'side');
  assert.equal(ops.at(-1).color, muted.color, 'task colours stay off the muted strip');
});

test('agent lighting mutes the strip and Off restores the original side configuration', async t => {
  const s = await fakeService(t, { tasks: [{ id: 'a', status: 'running' }] });
  await s.command({ op: 'settings', settings: { codexEnabled: true, codexSelectedPulse: false, brightness: 100 } });
  await until(
    async () => (await s.operations()).filter(x => x.op === 'side').at(-1),
    op => op && op.color === '#000000' && op.brightness === 0,
    'agent lighting did not mute the side strip',
  );
  assert.equal((await s.operations()).filter(x => x.op === 'sideSync').length, 0, 'frame-following side writes are retired');
  assert.equal((await s.state()).device.state[10], 0, 'the owned strip stays muted');
  await s.command({ op: 'agentMode', source: 'codex', enabled: false });
  await until(s.state, v => v.device.state[10] === 65, 'Off did not restore the original side strip');
  assert.equal((await s.state()).device.state[10], 65, 'Off restores the original side brightness');
});

test('static artwork leaves the side strip untouched and stop keeps its configuration', async t => {
  const s = await fakeService(t);
  await s.command({ op: 'settings', settings: { autoConnect: false, codexEnabled: false, brightness: 100 } });
  await s.command({ op: 'preview', colors: art });
  await until(s.state, v => v.playback.mode === 'static', 'preview did not start');
  await wait(400);
  const sides = (await s.operations()).filter(x => x.op === 'side');
  assert.equal((await s.operations()).filter(x => x.op === 'sideSync').length, 0, 'frame-following side writes are retired');
  assert.ok(!sides.some(x => x.color === '#123456'), 'ordinary artwork never leases the side strip');
  await s.command({ op: 'stop' });
  assert.equal((await s.state()).device.state[10], 65, 'stop keeps the original side configuration');
});

test('a quota colour keeps owning the strip while it is enabled', async t => {
  const s = await fakeService(t);
  await s.command({ op: 'settings', settings: { quotaSideEnabled: true } });
  await until(s.state, state => state.device.sideColor === '#6f9e85', 'quota colour was not applied');
  await s.command({ op: 'preview', colors: art });
  await until(s.state, state => state.playback.mode === 'static', 'preview did not start');
  await wait(400);
  const operations = await s.operations();
  assert.equal(
    operations.filter(x => x.op === 'sideSync').length,
    0,
    'frame-following side writes are retired',
  );
  assert.ok(
    operations.filter(x => x.op === 'side' && x.color === '#6f9e85').length > 0,
    'the quota colour keeps its verified side lease',
  );
  await s.command({ op: 'stop' });
});
