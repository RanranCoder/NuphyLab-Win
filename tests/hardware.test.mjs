import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, writeFile, readFile, chmod, rm } from "node:fs/promises";
import path from "node:path";
import { tmpdir } from "node:os";
import { once } from "node:events";
import { Hardware, hardwareErrorMessage } from "../server/hardware.mjs";
import { translate } from "../shared/i18n.mjs";

test("lighting errors give a usable next step and never falsely report restoration", () => {
  const detail = "D5 mismatch: expected [21,100], observed [0,0].";
  const off = hardwareErrorMessage("LIGHTING_DISABLED", detail);
  assert.match(off, /Fn＋↑/);
  assert.doesNotMatch(off, /D5|\[|STATE_VERIFY/);
  assert.match(translate("en", off), /Press Fn/);
  const preset = hardwareErrorMessage("PRESET_RECOVERY_CONFLICT", "raw preset diagnostic");
  assert.match(preset, /原始备份已保留/);
  assert.doesNotMatch(preset, /raw preset diagnostic/);
  assert.match(translate("en", preset), /backup has been retained/);
  const failed = hardwareErrorMessage("STATE_VERIFY_FAILED", detail);
  assert.doesNotMatch(failed, /已恢复/);
  const restored = hardwareErrorMessage("STATE_VERIFY_FAILED", detail + " Original lighting was restored and verified.");
  assert.match(restored, /已恢复/);
  assert.match(translate("en", restored), /original lighting has been restored/);
  const pending = hardwareErrorMessage("RESTORE_REQUIRED", detail);
  assert.match(pending, /尚未恢复/);
  assert.doesNotMatch(pending, /已恢复/);
  assert.equal(hardwareErrorMessage("UNKNOWN", "keep this diagnostic"), "keep this diagnostic");
});

// This executable is a JSONL simulator. It does not import IOKit, launch the
// native helper, enumerate USB, post application keys, or touch a real backup.
async function fakeHardware(t, configuration = {}) {
  const dir = await mkdtemp(path.join(tmpdir(), "air-studio-fake-hardware-"));
  // .mjs so Hardware spawns it with node; Windows cannot exec a bare script.
  const binary = path.join(dir, "fake-helper.mjs");
  const backup = path.join(dir, "test-configuration.json");
  await writeFile(backup, JSON.stringify(configuration));
  await writeFile(
    binary,
    `#!${process.execPath}
import {createInterface} from 'node:readline';
import {readFileSync,appendFileSync} from 'node:fs';
const file=process.argv[process.argv.indexOf('--backup')+1];
const config=JSON.parse(readFileSync(file,'utf8'));
let connected=false,armed=false,pending=Boolean(config.recoveryPending),restoreAttempts=0,sameChunkRemoved=false,matchingReplies=0,connectAttempts=0;
const answer=(message,result)=>{
 let output=JSON.stringify({id:message.id,ok:true,result})+'\\n';
 if(config.sameChunkRemovalOp===message.op&&!sameChunkRemoved&&matchingReplies++>=(config.sameChunkRemovalSkip??0)){
  sameChunkRemoved=true;connected=false;armed=false;pending=true;
  output+=JSON.stringify({event:'disconnected',needsRestore:pending})+'\\n';
 }
 process.stdout.write(output);
};
const lines=createInterface({input:process.stdin});
lines.on('line',line=>{
 const message=JSON.parse(line);appendFileSync(file+'.log',message.op+'\\n');
 const state=()=>({connected,armed,recoveryPending:pending,needsRestore:pending,firmware:[16,0,1,170,6,0,0,0],firmwareVersion:'1.0.16.6',ledCount:104,
  ...(config.quietIdentity?{identified:true,transport:'USB',vendorId:0x19f5,productId:0x1028,modelId:'air75-v3',keyLedCount:84,protocolReady:true,readOnly:false}:{}),
  capabilities:{perKey:true,...(config.quietIdentity?{readProbeVerified:true}:{}),...(config.connectionWake!==undefined?{connectionWake:config.connectionWake}:{})},error:null});
 switch(message.op){
  case 'codexControl':process.stdout.write(JSON.stringify({id:message.id,ok:false,error:{code:'CONTROL_NOT_FOUND',message:'unavailable',controlDiagnostic:config.controlDiagnostic}})+'\\n');break;
  case 'connect':if(++connectAttempts<=(config.missingConnectAttempts??0)){process.stdout.write(JSON.stringify({id:message.id,ok:false,error:{code:'DEVICE_NOT_FOUND',message:'Waiting for keyboard.'}})+'\\n');break;}connected=true;answer(message,state());break;
  case 'status':answer(message,state());break;
  case 'arm':if(pending&&!armed){process.stdout.write(JSON.stringify({id:message.id,ok:false,error:{code:'RECOVERY_REQUIRED',message:'A previous lighting backup exists.'}})+'\\n');break;}armed=true;pending=true;answer(message,state());break;
  case 'armConnectionWake':armed=true;pending=true;answer(message,{...state(),quiet:true});break;
  case 'paint':if(config.removeDuringPaint)setTimeout(()=>{connected=false;armed=false;process.stdout.write(JSON.stringify({event:'disconnected',needsRestore:pending})+'\\n');},5);setTimeout(()=>answer(message,{painted:84}),config.paintDelay??0);break;
  case 'restoreKeys':if(config.keyRestoreError){process.stdout.write(JSON.stringify({id:message.id,ok:false,error:{message:'simulated key restoration failed'}})+'\\n');}else answer(message,{restored:true});break;
  case 'restore':if(config.restoreError||++restoreAttempts<=(config.restoreFailures??0)){process.stdout.write(JSON.stringify({id:message.id,ok:false,error:{code:'STATE_VERIFY_FAILED',message:'simulated restoration failed'}})+'\\n');}else{armed=false;if(!config.unverifiedRestore)pending=false;answer(message,{...(config.minimalRestore?{}:state()),restored:!config.unverifiedRestore,verified:!config.unverifiedRestore});}break;
  case 'disconnect':connected=false;answer(message,state());break;
  case 'simulateRemoval':connected=false;armed=false;process.stdout.write(JSON.stringify({event:'disconnected',needsRestore:pending})+'\\n');answer(message,{});break;
  case 'quit':answer(message,{quitting:true});setTimeout(()=>{if(config.finalKeyError)process.stdout.write(JSON.stringify({event:'keyRestoreFailed',error:config.finalKeyError})+'\\n');if(config.finalDiagnostic)process.stderr.write(config.finalDiagnostic+'\\n');process.exit(config.quitExit??0);},config.quitDelay??40);break;
  default:answer(message,{});
 }
});
`,
  );
  await chmod(binary, 0o700);
  const hardware = new Hardware(binary, backup);
  t.after(async () => {
    if (hardware.child) {
      const child = hardware.child;
      const exited = once(child, "exit");
      child.kill("SIGKILL");
      await exited;
    }
    await rm(dir, { recursive: true, force: true });
  });
  return {
    hardware,
    operations: async () =>
      (await readFile(backup + ".log", "utf8")).trim().split("\n"),
  };
}

test("reconnect restores an existing backup before allowing another arm", async (t) => {
  const { hardware, operations } = await fakeHardware(t, {
    recoveryPending: true,
  });
  const result = await hardware.connect();
  assert.equal(result.connected, true);
  assert.equal(result.recoveryPending, false);
  await hardware.arm();
  assert.deepEqual((await operations()).slice(0, 5), [
    "connect",
    "restore",
    "status",
    "status",
    "arm",
  ]);
  await hardware.close();
});

test('native control diagnostics survive JSONL errors without carrying target content',async t=>{
  const {hardware}=await fakeHardware(t,{controlDiagnostic:{visitedNodes:1,webAreasSeen:0,enableStatus:'requested',
    title:'private chat',url:'app://-/private',focusRole:'private text',elapsedMs:200,scanLimited:false}});
  await hardware.connect();
  await assert.rejects(hardware.request('codexControl',{action:'toggleFastMode'}),error=>{
    assert.equal(error.code,'CONTROL_NOT_FOUND');
    assert.deepEqual(error.controlDiagnostic,{enableStatus:'requested',visitedNodes:1,webAreasSeen:0,elapsedMs:200,scanLimited:false});
    return true;
  });
});

test('verified quiet wake continues the durable original without showing a restore first',async t=>{
  const {hardware,operations}=await fakeHardware(t,{recoveryPending:true,quietIdentity:true,connectionWake:true});
  const connected=await hardware.connect({connectionWake:true});
  assert.equal(connected.recoveryPending,true,'original journal must remain pending until normal restoration');
  await hardware.arm({connectionWake:true});
  assert.equal(hardware.state.armed,true);
  assert.deepEqual(await operations(),['connect','armConnectionWake']);
  await hardware.restore();
  assert.equal(hardware.state.recoveryPending,false);
  assert.deepEqual(await operations(),['connect','armConnectionWake','restore']);
});

test('quiet wake requires its explicit native capability and full identity',async t=>{
  for(const config of [{quietIdentity:true},{quietIdentity:true,connectionWake:false},{connectionWake:true}]) {
    const {hardware,operations}=await fakeHardware(t,{recoveryPending:true,...config});
    await hardware.connect({connectionWake:true});
    assert.equal(hardware.state.recoveryPending,false,'unsupported quiet path retains restore-first connection');
    await assert.rejects(hardware.arm({connectionWake:true}),error=>error.code==='CONNECTION_WAKE_UNSUPPORTED');
    assert.deepEqual(await operations(),['connect','restore','status']);
  }
});

test('ordinary connections still restore first even when the helper supports wake preparation',async t=>{
  const {hardware,operations}=await fakeHardware(t,{recoveryPending:true,quietIdentity:true,connectionWake:true});
  await hardware.connect();
  assert.equal(hardware.state.recoveryPending,false);
  assert.deepEqual(await operations(),['connect','restore','status']);
});

test('removal in the same quiet-arm reply cannot publish an armed replacement session',async t=>{
  const {hardware,operations}=await fakeHardware(t,{quietIdentity:true,connectionWake:true,sameChunkRemovalOp:'armConnectionWake'});
  await hardware.connect({connectionWake:true});
  await assert.rejects(hardware.arm({connectionWake:true}),error=>error.code==='SESSION_CHANGED');
  assert.equal(hardware.state.connected,false);
  assert.equal(hardware.state.armed,false);
  assert.deepEqual(await operations(),['connect','armConnectionWake']);
});

test("failed recovery retains device identity and later recovery clears the error immediately", async (t) => {
  const { hardware } = await fakeHardware(t, { recoveryPending: true, restoreFailures: 1, minimalRestore: true });
  await assert.rejects(hardware.connect());
  for (const state of [hardware.state, await hardware.status()]) {
    assert.equal(state.connected, true);
    assert.equal(state.firmware, "1.0.16.6");
    assert.equal(state.ledCount, 104);
    assert.equal(state.capabilities.perKey, true);
    assert.equal(state.needsRestore, true);
    assert.equal(state.errorCode, "STATE_VERIFY_FAILED");
    assert.ok(state.error);
  }
  await hardware.restore();
  assert.equal(hardware.state.needsRestore, false);
  assert.equal(hardware.state.recoveryPending, false);
  assert.equal(hardware.state.error, null);
  assert.equal(hardware.state.errorCode, null);
  assert.equal(hardware.state.firmware, "1.0.16.6");
  await hardware.close();
});

test("unverified restoration never clears pending recovery", async (t) => {
  const { hardware } = await fakeHardware(t, { recoveryPending: true, unverifiedRestore: true });
  await assert.rejects(hardware.connect(), /校验/);
  assert.equal(hardware.state.recoveryPending, true);
  assert.equal(hardware.state.connected, true);
});
test("play retries unfinished recovery after USB identification instead of surfacing RECOVERY_REQUIRED",async t=>{
  const {hardware,operations}=await fakeHardware(t,{recoveryPending:true,restoreFailures:1});
  await assert.rejects(hardware.connect());
  assert.equal(hardware.state.connected,true);
  await hardware.arm();
  assert.equal(hardware.state.armed,true);assert.equal(hardware.state.error,null);
  assert.deepEqual((await operations()).slice(-3),['status','restore','arm']);
  await hardware.close();
});
test("failed or unverified pending recovery prevents any new arm",async t=>{
  for(const config of [{restoreError:true},{unverifiedRestore:true}]){
    const {hardware,operations}=await fakeHardware(t,{recoveryPending:true,...config});
    await assert.rejects(hardware.connect());await assert.rejects(hardware.arm());
    assert.equal((await operations()).includes('arm'),false);assert.equal(hardware.state.armed,false);
  }
});
test("quit after unplug defers lighting to the helper without trying to write to an absent device",async t=>{
  const {hardware,operations}=await fakeHardware(t);
  await hardware.connect();await hardware.arm();await hardware.request('simulateRemoval');
  assert.equal(hardware.state.recoveryPending,true);
  await hardware.close();
  const ops=await operations();assert.deepEqual(ops.slice(ops.indexOf('simulateRemoval')+1),['restoreKeys','quit']);
});

test("a clean unplug does not invent a lighting recovery requirement", async (t) => {
  const { hardware } = await fakeHardware(t);
  await hardware.connect();
  await hardware.request("simulateRemoval");
  assert.equal(hardware.state.recoveryPending, false);
  assert.equal(hardware.state.needsRestore, false);
  await hardware.close();
});

test("status reconstructs firmware after stale UI metadata without losing the raw bytes", () => {
  const hardware = new Hardware("unused", "unused");
  const firmware = [17,2,1,170,1,2,0,0];
  hardware.updateState({ connected: true, firmware });
  assert.equal(hardware.state.firmware, "1.2.17.513");
  assert.deepEqual(hardware.state.firmwareBytes, firmware);
});

test("close drains the pending paint then restores and waits for helper exit", async (t) => {
  const { hardware, operations } = await fakeHardware(t, {
    paintDelay: 60,
    quitDelay: 60,
  });
  await hardware.connect();
  await hardware.arm();
  const paint = hardware.paint(Array(84).fill("#101010"));
  await Promise.all([paint, hardware.close()]);
  assert.equal(hardware.child, null);
  assert.deepEqual(await operations(), [
    "connect",
    "status",
    "arm",
    "paint",
    "restoreKeys",
    "restore",
    "quit",
  ]);
});

test("restoration failure propagates instead of reporting clean shutdown", async (t) => {
  const { hardware, operations } = await fakeHardware(t, {
    restoreError: true,
    quitExit: 2,
  });
  await hardware.connect();
  await hardware.arm();
  await assert.rejects(hardware.close());
  assert.ok((await operations()).includes("quit"));
});

test("quit failure is detected even if the JavaScript connection was already lost", async (t) => {
  const { hardware } = await fakeHardware(t, { quitExit: 2 });
  await hardware.connect();
  hardware.state.connected = false;
  await assert.rejects(hardware.close(), /退出|恢复|失败|exit|restore/i);
});

test("key restoration failure never skips lighting restoration and helper shutdown", async (t) => {
  const {hardware,operations}=await fakeHardware(t,{keyRestoreError:true});
  await hardware.connect();await hardware.arm();
  await assert.rejects(hardware.close(),/key restoration failed/);
  assert.deepEqual((await operations()).slice(-3),['restoreKeys','restore','quit']);
});

test("final key restore error is drained and reported separately from lighting", async (t) => {
  const {hardware}=await fakeHardware(t,{quitExit:2,finalKeyError:'KEY_MAPPING_RESTORE: function keys remain'});
  await hardware.connect();await hardware.arm();
  await assert.rejects(hardware.close(),/KEY_MAPPING_RESTORE: function keys remain/);
  assert.equal(hardware.restoreFailure,null);
});

test("unexpected helper exit includes its last diagnostic and exit status", async (t) => {
  const {hardware}=await fakeHardware(t,{quitExit:2,finalDiagnostic:'failed to remove key mapping journal'});
  await hardware.connect();let diagnostic='';hardware.on('diagnostic',detail=>diagnostic+=detail);
  await assert.rejects(hardware.close(),/code=2.*failed to remove key mapping journal/);
  assert.match(diagnostic,/failed to remove key mapping journal/);
});

test("the native disconnected event immediately invalidates stale connected and armed state", async (t) => {
  const { hardware } = await fakeHardware(t);
  await hardware.connect();
  await hardware.arm();
  await hardware.request("simulateRemoval");
  assert.equal(hardware.state.connected, false);
  assert.equal(hardware.state.armed, false);
  await hardware.close();
});


test("unplug cancels a late paint acknowledgement and discards queued writes from the previous USB session",async t=>{
  const {hardware,operations}=await fakeHardware(t,{removeDuringPaint:true,paintDelay:80});
  await hardware.connect();
  const results=await Promise.allSettled([hardware.paint([]),hardware.paint([])]);
  assert(results.every(result=>result.status==='rejected'&&result.reason.code==='SESSION_CHANGED'));
  assert.equal(hardware.state.connected,false);
  assert.equal((await operations()).filter(op=>op==='paint').length,1);
});
test("concurrent connect requests share one complete identification",async t=>{
  const {hardware,operations}=await fakeHardware(t);
  const results=await Promise.all([hardware.connect(),hardware.connect(),hardware.connect()]);
  assert(results.every(result=>result.connected));
  assert.equal((await operations()).filter(op=>op==='connect').length,1);
});
test("absent-device discovery reuses one quiet helper and performs no lighting operations",async t=>{
  const {hardware,operations}=await fakeHardware(t,{missingConnectAttempts:12});
  let helper,diagnostics='';hardware.on('diagnostic',detail=>diagnostics+=detail);
  for(let i=0;i<12;i++){
    await assert.rejects(hardware.connect(),error=>error.code==='DEVICE_NOT_FOUND');
    helper??=hardware.child;assert.equal(hardware.child,helper);
    assert.equal(hardware.state.connected,false);assert.equal(hardware.state.error,null);
  }
  assert.equal((await hardware.connect()).connected,true);
  assert.equal(hardware.child,helper);assert.equal(diagnostics,'');
  assert.deepEqual(await operations(),Array(13).fill('connect'));
});

for(const operation of ['connect','status','arm','restore','disconnect','paint']) {
  test(`${operation}: a reply and following removal in one stdout chunk cannot revive stale state or clear the backup`,async t=>{
    const {hardware,operations}=await fakeHardware(t,{sameChunkRemovalOp:operation,sameChunkRemovalSkip:operation==='status'?1:0});
    if(operation!=='connect')await hardware.connect();
    if(['status','restore','disconnect','paint'].includes(operation))await hardware.arm();
    let removalObserved=false;
    hardware.on('disconnected',()=>{removalObserved=true;assert.equal(hardware.state.connected,false);});
    const action=operation==='paint'?()=>hardware.paint([]):()=>hardware[operation]();
    await assert.rejects(action(),error=>error.code==='SESSION_CHANGED');
    assert.equal(removalObserved,true);
    assert.equal(hardware.state.connected,false);
    assert.equal(hardware.state.armed,false);
    assert.equal(hardware.state.identified,false);
    assert.equal(hardware.state.recoveryPending,true);
    assert.equal(hardware.state.needsRestore,true);
    const commands=await operations();
    assert.equal(commands.filter(op=>op===operation).length,operation==='status'?2:1,'uncertain USB writes must not be replayed');
    if(operation==='connect')assert.deepEqual(commands,['connect'],'stale identification cannot start restoration');
    await hardware.close();
  });
}

for(const route of ['connect','arm'])test(`automatic ${route} recovery cannot consume another profile's record`,async()=>{
 const hardware=new Hardware('/unused/fixture-only','/unused/fixture-only');const pending=new Set([0,1]);let profile=0,switched=false,armed=false;
 const requests=[],writes=[],snapshot=()=>({connected:true,identified:true,armed,readOnly:false,lightingProfile:profile,recoveryPending:pending.has(profile),capabilities:{boardSleepLease:false}});
 hardware.updateState(snapshot());hardware.request=async(op,args={})=>{
  requests.push({op,...args});if(op==='connect'||op==='status'){const observed=snapshot();if(!switched){profile=1;switched=true;}return observed;}
  if(op==='restore'){if(args.expectedProfile!==undefined&&args.expectedProfile!==profile)throw Object.assign(new Error('isolated switch'),{code:'LIGHTING_PROFILE_CHANGED'});writes.push(profile);pending.delete(profile);return {...snapshot(),verified:true};}
  if(op==='arm'){armed=true;return snapshot();}throw Error('unexpected '+op);
 };
 await assert.rejects(hardware[route](),{code:'LIGHTING_PROFILE_CHANGED'});assert.equal(requests.find(o=>o.op==='restore').expectedProfile,0);assert.deepEqual(writes,[]);assert.deepEqual([...pending],[0,1]);
 await hardware.restore({currentProfile:true});assert.equal(requests.at(-1).expectedProfile,undefined);assert.deepEqual(writes,[1]);assert.deepEqual([...pending],[0]);assert.equal(hardware.verifiedRestorations,1);
});

test('verified restore receipts belong to their own USB session and profile',async()=>{
 const hardware=new Hardware('/unused/fixture-only','/unused/fixture-only');hardware.updateState({connected:true,identified:true,lightingProfile:0,recoveryPending:true,readOnly:false});
 const mac={session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:0},win={...mac,profile:1};
 hardware.request=async()=>({verified:true,lightingProfile:1,recoveryPending:false});await hardware.restore({currentProfile:true});
 assert.equal(hardware.restorationVersion(mac),0);assert.equal(hardware.restorationVersion(win),1);
 assert.equal(hardware.restorationVersion({...win,session:'another'}),0);assert.equal(hardware.restorationVersion({...win,epoch:win.epoch+1}),0);
});

test('recovery acknowledgement survives a new lease but never acknowledges pending old sleep',async()=>{
 const hardware=new Hardware('/unused/fixture-only','/unused/fixture-only');
 hardware.updateState({connected:true,identified:true,lightingProfile:0,recoveryPending:true,readOnly:false,
  boardSleepLease:{pending:true}});
 const scope={session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:0};
 hardware.request=async()=>({verified:true,lightingProfile:0,recoveryPending:false,boardSleepLease:{pending:true}});
 await hardware.restore();
 assert.equal(hardware.restorationVersion(scope),0,'old board-global sleep is still outstanding');
 hardware.request=async()=>({verified:true,lightingProfile:0,recoveryPending:false,boardSleepLease:{pending:false}});
 await hardware.restore();
 assert.equal(hardware.restorationVersion(scope),1);
 hardware.updateState({connected:true,armed:true,lightingProfile:0,recoveryPending:true,boardSleepLease:{pending:true}});
 assert.equal(hardware.restorationVersion(scope),1,'the new artwork journal cannot undo the prior completed recovery');
 assert.equal(hardware.restorationVersion({...scope,profile:1}),0);
});

for(const [name,nested,top,completed] of [
 ['complete',{verified:true,boardSleepLease:{pending:false}},undefined,true],
 ['unverified',{verified:false,boardSleepLease:{pending:false}},undefined,false],
 ['still pending',{verified:true,boardSleepLease:{pending:true}},undefined,false],
 ['top-level pending wins',{verified:true,boardSleepLease:{pending:false}},{pending:true},false],
])test(`side-only restore normalizes only verified nested sleep metadata: ${name}`,async()=>{
 const hardware=new Hardware('/unused/fixture-only','/unused/fixture-only');
 hardware.updateState({connected:true,identified:true,lightingProfile:0,recoveryPending:true,readOnly:false,
  boardSleepLease:{pending:true}});
 const scope={session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:0};
 hardware.request=async()=>({verified:true,restored:true,lightingProfile:0,recoveryPending:false,
  sleepRestoration:nested,...(top ? {boardSleepLease:top} : {})});
 const result=await hardware.restore();
 assert.equal(hardware.state.boardSleepLease.pending,!completed);
 assert.equal(hardware.restorationVersion(scope),completed?1:0);
 if(completed)assert.equal(result.boardSleepLease.pending,false);
 assert.equal(hardware.restorationVersion({...scope,profile:1}),0);
});
