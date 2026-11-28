import {AGENT_COHORT_COLORS,agentLightZone,enabledAgentBindings} from '../shared/agent-cohort.mjs';
import {AmbientLighting,DEFAULT_AMBIENT_LIGHTING,validateAmbientLighting} from '../shared/ambient-lighting.mjs';
import {MusicRoutes} from './music-routes.mjs';
import {getKeyboardProfile,getCanvasCount} from '../shared/keyboard-models.mjs';
import {CodexAccessibilityBridge} from './codex-accessibility-bridge.mjs';
import {createNativeKeyVerifier} from './native-key-auth.mjs';
import {takeNativeHoldEnvironment} from './native-hold-env.mjs';
import http from "node:http";
import {AudioSession} from "./audio.mjs";
import {startFrameLoop} from "./frame-loop.mjs";
import {watchNativeParent} from './parent-lifetime.mjs';
import path from "node:path";
import os from "node:os";
import { fileURLToPath } from "node:url";
import { readFile, stat, mkdir, writeFile, rename } from "node:fs/promises";
import { randomBytes } from "node:crypto";
import { Store, validateColors, validateAnimation, validateSettings } from "./storage.mjs";
import { SelectionAI } from "./selection-ai.mjs";
import { Hardware,hasUnownedFunctionKeyHistory } from "./hardware.mjs";
import {ConnectionRecovery} from './connection-recovery.mjs';
import {AirConnectionWake} from './connection-wake.mjs';
import {AIR_CONNECTION_WAKE_DURATION_MS} from '../shared/air-connection-wake.mjs';
import {KeyAdaptation} from './key-adaptation.mjs';
import {KeyCapture} from './key-capture.mjs';
import {BluetoothInput} from './bluetooth-input.mjs';
import { FirmwareChecker, FIRMWARE_URL } from "./firmware.mjs";
import { CodexAdapter, describeAction } from "./codex.mjs";
import {CodexKeyGestures,PhysicalPressGate,resolveCodexShortcut} from './codex-shortcuts.mjs';
import { CodexLights, StableTaskSlots, resolveWholeTask } from "../shared/codex-lighting.mjs";
import {codexBindings, rebindCodexKey} from '../shared/codex-keys.mjs';
import { ClaudeCodeAdapter } from "./claude-code.mjs";
import { ClaudeLights, resolveClaudeSlots, resolveClaudeWholeTask, CLAUDE_ATTENTION_RANK } from "../shared/claude-lighting.mjs";
import { claudeBindings, rebindClaudeKey } from "../shared/claude-keys.mjs";
import { LightingPower } from "../shared/lighting-power.mjs";
import { layout, blank, defaultAnimation, setLayoutModel, getLayoutModel } from "../shared/layout.mjs";
import { validateGameType } from "../shared/games.mjs";
import { GameSession } from "./games.mjs";
import { TriggerEffect } from "./trigger.mjs";
import { TRIGGER_KEYS, TYPING_KEYS, validateTrigger } from "../shared/trigger.mjs";
import {
  renderAnimation,
  animationDuration,
  scaleColor,
} from "./engine.mjs";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
// Per-platform defaults keep `npm start` working without environment setup.
const defaultDataDir =
  process.platform === "win32"
    ? path.join(process.env.APPDATA ?? path.join(os.homedir(), "AppData", "Roaming"), "Air Studio")
    : path.join(os.homedir(), "Library/Application Support/Air Studio");
const dataDir = process.env.AIR_STUDIO_DATA ?? defaultDataDir;
// Only the platform default directory may import the legacy music library;
// an isolated AIR_STUDIO_DATA (tests, portable copies) must never reach it.
const musicRoutes=new MusicRoutes(dataDir,path.resolve(dataDir)===path.resolve(defaultDataDir)?{}:{source:null});
const port = Number(process.env.AIR_STUDIO_PORT || process.env.AIR_STUDIO_PREFERRED_PORT || 0),
  token = process.env.AIR_STUDIO_TOKEN ?? randomBytes(32).toString("hex");
const store = await new Store(dataDir).load();
// Smart Selection (智能框选) AI service: preferences + API keys live server-side
// (keys never reach the WebView); /api/selection routes mounted below.
const selectionAI = new SelectionAI(dataDir);
const hostLanguage = process.env.AIR_STUDIO_SYSTEM_LANGUAGE;
const systemInterfaceLanguage = ["en", "zh-CN"].includes(hostLanguage) ? hostLanguage :
  (new Intl.DateTimeFormat().resolvedOptions().locale.startsWith("zh") ? "zh-CN" : "en");
function interfaceSettings(settings) {
  return { ...settings, languagePreference: settings.language,
    language: settings.language === "system" ? systemInterfaceLanguage : settings.language };
}
const ambientLighting = new AmbientLighting();
const ambientSettings = () => store.data.settings.ambientLighting ?? DEFAULT_AMBIENT_LIGHTING;
const verifiedNativeGesture=Symbol('verifiedNativeGesture');
const sideOperationFailure=Symbol('sideOperationFailure');
const verifyNativeKey=createNativeKeyVerifier();
const nativeHoldEnvironment=takeNativeHoldEnvironment();
// Written by scripts/package.mjs. Absent when running from source.
const build = await readFile(path.join(root, "signing.json"), "utf8")
  .then(text => { const value = JSON.parse(text); return { version: String(value.version ?? ""), platform: process.platform, arch: process.arch, adhoc: value.adhoc === true, identity: String(value.identity ?? ""), packagedAt: String(value.packagedAt ?? "") }; })
  .catch(() => ({ adhoc: false, identity: "", packagedAt: "" }));
const hardware = new Hardware(
  process.env.AIR_STUDIO_HID ?? path.join(root, "bin", process.platform === "win32" ? "HIDBridge.exe" : "HIDBridge"),
  path.join(dataDir, "original-lighting.json"),
  {nativeHoldEnvironment},
);
hardware.setOutputColorProfile(store.data.settings.outputColorProfile);
const codex = new CodexAdapter();
const keyAdaptation = new KeyAdaptation(hardware);
const connectionRecovery = new ConnectionRecovery();
const connectionWake = new AirConnectionWake();
hardware.on('disconnected', () => {
  connectionWake.absent();
  resetAggregateObservation();
  invalidateLightingCache();
  connectionRecovery.disconnected();
});
hardware.on('disconnect', () => {
  resetAggregateObservation();
  cancelConnectionWake('helperLost');
  connectionRecovery.disconnected();
});
const bluetoothInput = new BluetoothInput(hardware);
const codexPresses=new PhysicalPressGate();
const codexCommandBridge=new CodexAccessibilityBridge({
  prepare:()=>hardware.request('codexPrepare'),
  enabled:()=>!stopping&&store.data.settings.agentSource!=='claude'&&store.data.settings.claudeEnabled!==true
});
async function resolveAvailableCodexShortcut(action) {
  if(['toggleFastMode','dictation','approve','decline','sendPrompt'].includes(action.id)) {
    let opener;
    if(action.id==='toggleFastMode')try {
      const shortcut=await resolveCodexShortcut(describeAction('modelPicker'),{blockedCodes:codexBindings(store.data.settings).map(key=>key.code),avoidCollisions:true});
      const flags=[...(shortcut.modifiers??[])].sort().join(',');
      if(shortcut.code==='KeyM'&&flags==='control,shift'||/^F(1[3-9]|20)$/.test(shortcut.code)&&shortcut.modifiers?.some(flag=>flag!=='fn'))
        opener={keyCode:shortcut.keyCode,modifiers:shortcut.modifiers};
    }catch{}
    return {delivery:'accessibility',action:action.id,...(opener?{opener}:{})};
  }
  return resolveCodexShortcut(action,{blockedCodes:codexBindings(store.data.settings).map(key=>key.code)});
}
const codexGestures=new CodexKeyGestures({
  send:request=>hardware.request(request.delivery==='accessibility'?'codexControl':'shortcut',request).catch(error=>{
    if(error.code==='ACCESSIBILITY_REQUIRED')throw Object.assign(new Error('发送系统快捷键需要辅助功能权限，请在系统设置中为 NuPhyLab 开启。'),{code:error.code});
    throw error;
  }),
  resolve:resolveAvailableCodexShortcut
});
void codexGestures.inspectDictation(describeAction('dictation'));
setInterval(()=>{void codexGestures.inspectDictation(describeAction('dictation'));void codexCommandBridge.inspect();},2000).unref();
setImmediate(()=>void codexCommandBridge.inspect());

const codexLights = new CodexLights();
const claude = new ClaudeCodeAdapter({ dataDir });
const claudeLights = new ClaudeLights();
const lightPower = new LightingPower();
let lightSleepStarted = null, lastIdlePoll = -Infinity, systemIdleAvailable = null;
codex.track?.([...(store.data.settings.slotIds ?? []),store.data.settings.codexWholeTaskId]);
claude.track([...(store.data.settings.claudeSlotIds ?? []),store.data.settings.claudeWholeTaskId]);
let firmware = new FirmwareChecker();
const game = new GameSession(store.data.gameBestScores);
const trigger = new TriggerEffect();
const audio = new AudioSession();
let triggerMonitor = "off", triggerWarning = null, triggerGeneration = 0;
let colors = blank(),
  previewColors = blank(),
  baseColors = blank(),
  animation = { ...defaultAnimation },
  started = 0,
  lastGameTick = 0,
  lastFrame = "",
  lastCommittedWire = null,
  stopping = false,
  busy = false,
  wakeReleasePending = null,
  wakeHandoffInProgress = false,
  explicitDisconnect = false,
  commandTail = Promise.resolve(),
  lastStatusCheck = -Infinity,
  lastQuotaColor = null,
  quotaChanged = -Infinity,
  integrationsSuspended = false,
  gameSideMuted = false;
const agentOffOutputPending = new Map();
const wakeFailureBarriers = new Map();
const recoveryScopeKey=scope=>JSON.stringify([scope.session,scope.epoch,scope.profile]);
let playback = {
  mode: "idle",
  playing: false,
  fps: 0,
  framesSent: 0,
  lastError: null,
};
let suspendedScene = null,
  pendingSceneRestore = false,
  frameTimes = [];
const recordWarnings = new Map();
const recordRetryAt = new Map();
const taskSlots = new StableTaskSlots();
let publishedCodexSlots = null;
let publishedClaudeSlots = null, agentOutputReceipt = null, agentSideReceipt = null;
const resolveCodexSlots = (snap = codex.snapshot()) => taskSlots.resolve(snap.tasks ?? [], store.data.settings);
// While USB displays task lights, the UI and physical keys use the same
// acknowledged frame. A poll must not move a task before its RGB reaches USB.
const codexOwnsLights = () => agentOwnsLights('codex');
const slots = () => codexOwnsLights() && publishedCodexSlots !== null ? publishedCodexSlots : resolveCodexSlots();
const capturedKeyContext = Symbol('capturedKeyContext');
const taskOpenContext = Symbol('taskOpenContext');
const capturedKeyGestures = new Map();
let keyBindingEpoch = 0;
const keyGestureTrace = [];
// Delivery metadata only: neither an OS open result nor this ring confirms the
// final Codex chat. Keep one row per attempted task delivery, not per key event.
const taskOpenTrace = [];
const pendingTaskOpens = new Map();
function beginTaskOpen(req,threadId) {
  const context=req[taskOpenContext];
  const row={diagnosticId:`task-open:${randomBytes(16).toString('hex')}`,at:Date.now(),targetId:threadId,
    expectedURI:`codex://threads/${encodeURIComponent(threadId)}`,origin:context?'physical-key':'task-action',
    ...(context??{}),transport:'pending',osAccepted:null,handlerSnapshot:null};
  taskOpenTrace.push(row);
  if(taskOpenTrace.length>32)pendingTaskOpens.delete(taskOpenTrace.shift().diagnosticId);
  pendingTaskOpens.set(row.diagnosticId,row);
  return row;
}
hardware.on('taskOpenResult',event=>{
  const row=pendingTaskOpens.get(event?.diagnosticId);
  if(!row||row.finalURI!==undefined||event.threadId!==row.targetId||event.uri!==row.expectedURI
    ||typeof event.osAccepted!=='boolean'||!Number.isFinite(event.at)||event.at<0
    ||typeof event.handler?.available!=='boolean')return;
  const field=(value,limit)=>typeof value==='string'&&value.length<=limit&&/^[A-Za-z0-9._-]+$/.test(value)?value:null;
  row.finalURI=event.uri;
  row.helperAt=event.at;
  row.osAccepted=event.osAccepted;
  row.handlerSnapshot={available:event.handler.available,bundleId:field(event.handler.bundleId,160),
    version:field(event.handler.version,80),build:field(event.handler.build,80)};
});
function finishTaskOpen(row,error) {
  row.transport=error?'failed':'resolved';
  if(error)row.failureCode=['TASK_OPEN_FAILED','INVALID_TASK','BACKPRESSURE','SESSION_CHANGED','INTERNAL_ERROR'].includes(error.code)?error.code:'TRANSPORT_ERROR';
  row.finishedAt=Date.now();
  pendingTaskOpens.delete(row.diagnosticId);
}
function physicalGesture(req) {
  if(req.gestureId===undefined)return null;
  if(typeof req.gestureId!=='string'||!req.gestureId.length||req.gestureId.length>160||!/^[A-Za-z0-9:._-]+$/.test(req.gestureId)
    || !['eventTap','carbon','local'].includes(req.eventSource)
    || !['down','up'].includes(req.phase)
    || (req.eventTime!==undefined&&(!Number.isFinite(req.eventTime)||req.eventTime<0)))throw new Error('按键手势无效');
  return {id:req.gestureId,source:req.eventSource,time:req.eventTime};
}
function traceKeyGesture(req,stage,detail={}) {
  if(!/^F(?:[1-9]|1[0-2])$/.test(req.code??''))return;
  keyGestureTrace.push({at:Date.now(),stage,code:req.code,source:['eventTap','carbon','local'].includes(req.eventSource)?req.eventSource:'legacy',phase:['down','up'].includes(req.phase)?req.phase:'tap',
    gestureId:req.gestureId??null,...(req.gestureId!==undefined&&typeof req.eventTime==='number'?{eventTime:req.eventTime}:{}),...detail});
  if(keyGestureTrace.length>64)keyGestureTrace.shift();
}
function captureTaskRequest(req) {
  const gesture=req?.op==='codexKey'?physicalGesture(req):null;
  if (!req || req.phase === 'up') return req;
  const physical=req.op==='codexKey',source=agentSource();
  const index=physical?agentBindings().findIndex(key=>key.code===req.code):req.index;
  if(!physical && !(req.op==='codexSlot' && source==='codex' && Number.isInteger(index) && index>=0 && index<6))return req;
  // Every physical key keeps the source, binding epoch and resolved target at
  // HTTP receipt, before a queued source/binding update can finish. A duplicate
  // identity always reuses its first context, including commands and Claude.
  // Symbols cannot be supplied by an external JSON client.
  const identity=gesture?`${req.code}:${gesture.id}`:null;
  let target=identity?capturedKeyGestures.get(identity):undefined;
  if(!target){
    const task=index>=0&&index<6;
    target=Object.freeze({index,source,epoch:keyBindingEpoch,
      id:task?(source==='claude'?claudeSlots():slots())[index]?.id??null
        :source==='claude'?(claudeSelected()??claudeSlots().find(Boolean))?.id??null:null,
      actionId:index>=6?(source==='claude'?store.data.settings.claudeCommandIds:store.data.settings.codexCommandIds)[index-6]??null:null});
    if(identity){
      capturedKeyGestures.set(identity,target);
      if(capturedKeyGestures.size>2048)capturedKeyGestures.delete(capturedKeyGestures.keys().next().value);
    }
  }
  if(gesture){
    traceKeyGesture(req,'received',{targetId:target.id});
  }
  return {...req, [capturedKeyContext]: target};
}
function keyBindingFingerprint(settings) {
  return JSON.stringify({source:settings.agentSource,codexEnabled:settings.codexEnabled,claudeEnabled:settings.claudeEnabled,
    codexKeys:codexBindings(settings).map(key=>key.code),claudeKeys:claudeBindings(settings).map(key=>key.code),
    codexCommands:settings.codexCommandIds,claudeCommands:settings.claudeCommandIds,
    zones:[settings.codexLightZone,settings.claudeLightZone],commandSwitches:[settings.codexCommandKeysEnabled,settings.claudeCommandKeysEnabled],
    codexTaskSource:settings.codexTaskSource,slotIds:settings.slotIds,
    claudeTaskSource:settings.claudeTaskSource,claudeSlotIds:settings.claudeSlotIds,claudeTaskAction:settings.claudeTaskAction});
}
function validateCapturedKey(req,index) {
  if((req[verifiedNativeGesture]===true || Object.hasOwn(req,'nativeKeyBindingEpoch')) && req.nativeKeyBindingEpoch!==keyBindingEpoch)
    throw new Error('按键绑定已更新，请重新按下');
  const captured=req[capturedKeyContext];
  if(captured && (captured.source!==agentSource() || captured.epoch!==keyBindingEpoch || captured.index!==index))
    throw new Error('按键绑定已更新，请重新按下');
  return captured;
}
function wakeCodexInteraction() {
  // An explicit successful action can resume timed-out lights. Ordinary polls,
  // typing and actions while already awake do not extend the one-hour timer.
  if (codexOwnsLights() && lightPower.sleeping) lightPower.wake();
}
// One integration owns the task and command keys at a time; both keep their own
// bindings, slots, colours and lighting settings while the other is inactive.
const agentSource = () => (store.data.settings.agentSource === "claude" ? "claude" : "codex");
const agentEnabled = () => store.data.settings.sidebarFeatures.includes("codex") &&
  (agentSource() === "claude" ? store.data.settings.claudeEnabled === true : store.data.settings.codexEnabled === true);
const sideSelected = (source=agentSource()) => agentLightZone(store.data.settings,source,hardware.state.modelId)==='side';
const activeAgentBindings = () => enabledAgentBindings(store.data.settings,agentSource(),agentBindings(),hardware.state.modelId);
let aggregateConnection = null, aggregateStartedAt = Infinity;
function startupRecoveryBlocked() {
  const key=recoveryScopeKey({session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:hardware.state.lightingProfile??0});
  const barrier=wakeFailureBarriers.get(key);
  if (!barrier) return false;
  // A verified recovery receipt describes the completed old lease. A new
  // artwork can arm immediately, creating its own valid pending journal before
  // the next poll; that new journal must not revive the old startup failure.
  if (hardware.restorationVersion(barrier)>barrier.restorations ||
      barrier.rollbackReported && !hardware.state.armed && !hardware.state.recoveryPending &&
      !hardware.state.needsRestore && !hardware.state.boardSleepLease?.pending) {
    wakeFailureBarriers.delete(key);return false;
  }
  return true;
}
const currentAggregateConnection = () => hardware.state.connected && !explicitDisconnect && !driverHandoff && !applicationUpdating && !stopping &&
  hardware.state.modelId==='air75-v3' && !startupRecoveryBlocked() && !hardware.state.lightingRecoveryPending && !hardware.state.sideRecoveryPending && !hardware.state.readOnly && hardware.state.capabilities?.sideWholeZone===true && agentEnabled() && sideSelected()
  ? JSON.stringify([agentSource(),hardware.state.connectionSessionId,hardware.transportEpoch,hardware.state.lightingProfile??0]) : null;
function syncAggregateObservation() {
  const connection=currentAggregateConnection();
  if(connection!==aggregateConnection) {
    for(const adapter of [codex,claude])adapter.observeAggregate?.(false);
    aggregateConnection=connection;aggregateStartedAt=connection===null?Infinity:Date.now();
    if(agentSideReceipt)agentSideReceipt={...agentSideReceipt,signature:null};
  }
  for (const [source,adapter] of [['codex',codex],['claude',claude]])
    adapter.observeAggregate?.(connection!==null && agentSource()===source);
}
function resetAggregateObservation() {
  for(const adapter of [codex,claude])adapter.observeAggregate?.(false);
  aggregateConnection=null;aggregateStartedAt=Infinity;
  syncAggregateObservation();
}
const currentAggregate = (aggregate) => aggregateConnection!==null && aggregateConnection===currentAggregateConnection() &&
  Number.isFinite(aggregate?.observedAt) && aggregate.observedAt>=aggregateStartedAt;
function sidePauseReason(source=agentSource()) {
  if(source!==agentSource())return 'inactiveSource';
  if(!agentEnabled()||!sideSelected(source))return 'off';
  if(stopping||driverHandoff||applicationUpdating)return 'handoff';
  if(explicitDisconnect||!hardware.state.connected)return 'disconnected';
  if(hardware.state.modelId!=='air75-v3'||hardware.state.readOnly||hardware.state.capabilities?.sideWholeZone!==true)return 'unsupported';
  if(connectionWake.active || wakeReleasePending || wakeHandoffInProgress)return 'connectionWake';
  if(startupRecoveryBlocked())return 'recovery';
  if(['game','trigger','audio'].includes(playback.mode))return playback.mode;
  if(integrationsSuspended)return 'paused';
  return null;
}
function sideSnapshot(source) {
  const aggregate=(source==='claude'?claude:codex).snapshot().aggregate??{status:'unknown',complete:false,fresh:false,count:0};
  const pausedReason=sidePauseReason(source), receipt=agentSideReceipt;
  const ownsOutput=pausedReason===null && currentAggregate(aggregate) && Boolean(receipt?.signature) && (!['completed','idle'].includes(aggregate.status)||aggregate.complete) && receipt?.source===source && receipt.session===hardware.state.connectionSessionId
    && receipt.epoch===hardware.transportEpoch && receipt.profile===(hardware.state.lightingProfile??0) && receipt.color===AGENT_COHORT_COLORS[aggregate.status]
    && receipt.brightness===Math.round(store.data.settings[`${source}Brightness`]??100) && aggregate.fresh;
  return {aggregate,ownsOutput,pausedReason:pausedReason??(ownsOutput?null:aggregate.status==='idle'?'idle':'waitingOutput'),
    color:ownsOutput?receipt.color:null,transport:'usb',bleReady:false};
}
async function releaseAgentSide() {
  const receipt=agentSideReceipt;
  if(!receipt)return;
  if(hardware.state.connected&&receipt.session===hardware.state.connectionSessionId&&receipt.epoch===hardware.transportEpoch&&receipt.profile===(hardware.state.lightingProfile??0))
    await updateSide({restore:true});
  agentSideReceipt=null;
}
async function syncAgentSide() {
  // A new task may already be visible when the last startup frame finishes.
  // Do not write its color until main restoration and side handoff both verify.
  if(connectionWake.active || wakeReleasePending || wakeHandoffInProgress)return;
  syncAggregateObservation();
  await finishDisabledAgentOutput();
  if(startupRecoveryBlocked())return;
  if(hardware.state.connected && !hardware.state.readOnly &&
     (hardware.state.sideRecoveryPending===true || hardware.state.lightingRecoveryPending===true)) {
    // A profile return can reload a dormant journal without reconnecting USB,
    // including one deferred across worker restarts. Recover it before a new
    // side owner; an already armed main canvas never enters this branch.
    if(hardware.state.sideRecoveryPending===true) await updateSide({restore:true});
    else await hardware.restore({expectedProfile:hardware.state.lightingProfile??0});
    await hardware.status();resetAggregateObservation();
  }
  // Retire the prior quota owner even when no task color is available yet.
  if(agentEnabled() && sideSelected() && lastQuotaColor!==null && hardware.state.connected) {
    await updateSide({restore:true});lastQuotaColor=null;quotaChanged=-Infinity;
  }
  const source=agentSource(), aggregate=(source==='claude'?claude:codex).snapshot().aggregate;
  const color=currentAggregate(aggregate)&&aggregate?.fresh&&(!['completed','idle'].includes(aggregate.status)||aggregate.complete)?AGENT_COHORT_COLORS[aggregate.status]:null;
  if(sidePauseReason()!==null||!color){await releaseAgentSide();return;}
  const brightness=Math.round(store.data.settings[`${source}Brightness`]??100);
  const signature=JSON.stringify([source,hardware.state.connectionSessionId,hardware.transportEpoch,hardware.state.lightingProfile??0,color,brightness]);
  if(agentSideReceipt?.signature===signature)return;
  const result=await updateSide({color,brightness},true);
  if(result.verified!==true && result.changed!==false)throw new Error('侧灯状态尚未确认');
  agentSideReceipt={source,session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:hardware.state.lightingProfile??0,color,brightness,signature};
  lastQuotaColor=null;gameSideMuted=false;
}
function agentLightingPauseReason(source = agentSource()) {
  if (source !== agentSource()) return 'inactiveSource';
  if (!agentEnabled()) return 'off';
  if (sideSelected(source)) return 'sideMode';
  if (driverHandoff || applicationUpdating) return 'handoff';
  if (explicitDisconnect || !hardware.state.connected) return 'disconnected';
  if (hardware.state.readOnly === true || hardware.state.capabilities?.perKey === false) return 'unsupported';
  if (keyCapture.active) return 'recording';
  if (['game', 'trigger'].includes(playback.mode)) return playback.mode;
  if (playback.editorId && ['static','animation','paused'].includes(playback.mode)) return 'editing';
  if (integrationsSuspended || !hardware.state.armed || !['agent', 'static', 'animation', 'paused', 'audio'].includes(playback.mode)) return 'waitingOutput';
  return null;
}
const agentLightingSource = () => agentLightingPauseReason() === null ? agentSource() : null;
function agentOwnsLights(source) {
  const receipt = agentOutputReceipt;
  return agentLightingPauseReason(source) === null && receipt?.source === source &&
    Number.isFinite(receipt.frameCommittedAt) &&
    receipt.connectionSessionId === hardware.state.connectionSessionId && receipt.transportEpoch === hardware.transportEpoch &&
    receipt.bindingEpoch === keyBindingEpoch && receipt.mode === (store.data.settings[`${source}LightMode`] === 'whole' ? 'whole' : 'keys');
}
function agentLightingSnapshot(source, lights, wholeTask) {
  const ownsOutput = agentOwnsLights(source), receipt = ownsOutput ? {...agentOutputReceipt} : null;
  return {...lights.snapshot(), sleeping:ownsOutput ? false : lightPower.sleeping, backgroundSleeping:lightPower.sleeping,
    ownsOutput, outputOwner:receipt, pausedReason:agentLightingPauseReason(source) ?? (ownsOutput ? null : 'waitingOutput'),
    mode:store.data.settings[`${source}LightMode`], zone:agentLightZone(store.data.settings,source,hardware.state.modelId), side:sideSnapshot(source),wholeTaskId:wholeTask?.id ?? null};
}
const agentBindings = () =>
  agentSource() === "claude" ? claudeBindings(store.data.settings) : codexBindings(store.data.settings);
const claudeTasks = () => claude.snapshot().tasks ?? [];
const claudeSlots = () => agentOwnsLights('claude') && publishedClaudeSlots !== null ? publishedClaudeSlots : resolveClaudeSlots(claudeTasks(), store.data.settings);
const claudeSelected = () => claudeTasks().find((task) => task.id === claudeLights.selectedId) ?? null;
let codexKeyHost = null, codexKeyEvent = null, codexKeyEventId = 0;
let nativeHostPermissions = null, driverHandoff = false, applicationUpdating = false, reconnectPlayback = null;
let nativeHelperPermissionsCheckedAt = 0;
let nativePermissionRevision = -1, nativePermissionPresentation = {};
const permissionKeys = ['inputMonitoring','accessibility','canPostEvents'];
function isPermissionSnapshot(value) {
  return value && typeof value === 'object' && !Array.isArray(value) &&
    permissionKeys.every(key => typeof value[key] === 'boolean');
}
function receiveNativePermissions(snapshot) {
  if (!isPermissionSnapshot(snapshot)) throw new Error('原生权限状态无效');
  const {systemPermissions,permissionRecoveryPending,permissionRevision}=snapshot;
  if ((Object.hasOwn(snapshot,'systemPermissions') && !isPermissionSnapshot(systemPermissions)) ||
      (Object.hasOwn(snapshot,'permissionRecoveryPending') && typeof permissionRecoveryPending !== 'boolean') ||
      (Object.hasOwn(snapshot,'permissionRevision') && (!Number.isSafeInteger(permissionRevision) || permissionRevision < 0)))
    throw new Error('原生权限状态无效');
  // A delayed native POST must not replace a newer WKWebView refresh reply.
  if (nativePermissionRevision >= 0 && (permissionRevision === undefined || permissionRevision <= nativePermissionRevision)) return;
  if (permissionRevision !== undefined) nativePermissionRevision=permissionRevision;
  nativeHostPermissions=Object.fromEntries(permissionKeys.map(key=>[key,snapshot[key]]));
  // A fresh process can see a grant before the running host can use it.
  // Keep that information separate from the operational gates.
  nativePermissionPresentation={
    ...(systemPermissions ? {systemPermissions:Object.fromEntries(permissionKeys.map(key=>[key,systemPermissions[key]]))} : {}),
    ...(permissionRecoveryPending === undefined ? {} : {permissionRecoveryPending}),
  };
}
function nativePermissions() {
  const helper=hardware.state.permissions ?? {inputMonitoring:null,accessibility:null,canPostEvents:null};
  if (!nativeHostPermissions) return helper;
  return {...helper,...Object.fromEntries(permissionKeys.map(key=>[key,helper[key]===true&&nativeHostPermissions[key]===true])),
    ...nativePermissionPresentation,source:'appHostAndHelper',host:nativeHostPermissions,helper};
}
let codexKeyRevision = 0, codexKeySignature = '';
let codexSetupRevision = 0;
const keyCapture = new KeyCapture();
let keyRecoveryInProgress = false;
const functionKeys = Array.from({length:12},(_,i)=>`F${i+1}`);
const bluetoothOnly = () => !hardware.state.connected && bluetoothInput.value.connected;
const codexPlaying = () => hardware.state.connected && ['game','trigger'].includes(playback.mode);
function codexKeysState() {
  const bindings=activeAgentBindings();
  const bindingScope=sideSelected()?(store.data.settings[`${agentSource()}CommandKeysEnabled`]!==false?'commands':'none')
    :(store.data.settings[`${agentSource()}CommandKeysEnabled`]!==false?'all':'tasks');
  const config={source:agentSource(),bindings,bindingScope,capturing:keyCapture.active,enabled:bindings.length>0&&agentEnabled() && !driverHandoff && !keyCapture.active && !codexPlaying()
    && (!store.data.settings.codexKeyAdaptation || (hardware.state.connected && !explicitDisconnect) || bluetoothOnly())};
  const signature=JSON.stringify(config);
  if(signature!==codexKeySignature){codexKeySignature=signature;codexKeyRevision++;}
  return {...config,bindingEpoch:keyBindingEpoch,physicalCodes:agentSource()==='codex'?codexBindings(store.data.settings).filter((_,index)=>index>=6&&describeAction(store.data.settings.codexCommandIds[index-6])?.requiresPhysicalPress).map(key=>key.code):[],dictationCodes:codexBindings(store.data.settings).filter((_,index)=>index>=6&&store.data.settings.codexCommandIds[index-6]==='dictation').map(key=>key.code),commandBridge:codexCommandBridge.snapshot(),revision:codexKeyRevision,setupRevision:codexSetupRevision,
    host:codexKeyHost && Date.now()-codexKeyHost.updatedAt<15000 ? codexKeyHost : null, lastEvent:codexKeyEvent,
    held:codexGestures.held,dictation:codexGestures.dictation,gestureTrace:[...keyGestureTrace],taskOpenTrace:[...taskOpenTrace]};
}
function syncKeyAdaptation(force=false) {
  if(keyRecoveryInProgress) return Promise.resolve(keyAdaptation.snapshot());
  return keyAdaptation.sync({enabled:!driverHandoff && (bluetoothOnly() || hardware.state.capabilities?.functionKeyAdaptation !== false) && (keyCapture.active || store.data.settings.codexKeyAdaptation || store.data.settings.codexKeycapFallback),
    keycapFallback:store.data.settings.codexKeycapFallback,
    active:keyCapture.active || (codexKeysState().enabled && codexKeysState().host?.suspended!==true),
    connected:hardware.state.connected && !explicitDisconnect,
    bluetooth:bluetoothOnly(),
    bluetoothIdentity:bluetoothInput.signature,
    hostPermissions:nativeHostPermissions,
    bindings:keyCapture.active ? functionKeys : activeAgentBindings().map(key=>key.code)},force);
}
async function refreshBluetooth(force=false) {
  const previous=bluetoothInput.signature;
  await bluetoothInput.refresh(force);
  if(previous!==bluetoothInput.signature) {
    codexSetupRevision++;
    codexPresses.reset();
    await codexGestures.release();
    // Refresh permission information even for users who use standard keys
    // without opting into the USB media-key adaptation layer.
    if(bluetoothOnly()) hardware.state.permissions=await hardware.request('permissions');
  }
  return bluetoothInput.snapshot();
}
async function identifiedKeyboard() {
  resetAggregateObservation();keyBindingEpoch++;
  const modelId = hardware.state.modelId ?? "air75-v3";
  firmware.setModel?.(modelId);
  if (getLayoutModel() === modelId) return;
  reconnectPlayback = null;
  // A different keyboard starts with its own idle canvas. A paused AIR game or
  // pattern must never resume at Kick's different RGB indices on a hot plug.
  await disableTrigger();
  audio.stop();
  game.status = "idle";
  setLayoutModel(modelId);
  game.select(game.type);
  colors = blank(); baseColors = blank();
  animation = { ...defaultAnimation };
  playback = { ...playback, mode: "idle", playing: false, elapsed: 0, lastError: null };
  pendingSceneRestore = false; suspendedScene = null;
  // The artwork/game belongs to its physical layout. The selected AI mode is
  // a separate user intent and must survive an automatic Air/Kick handoff.
  integrationsSuspended = !agentEnabled(); gameSideMuted = false;
  publishedCodexSlots = null; lastQuotaColor = null;
  invalidateLightingCache();
}
function state() {
  const codexState=codex.snapshot();
  const wholeTask=resolveWholeTask(codexState.tasks ?? [],store.data.settings,codexLights.selectedId);
  const claudeState=claude.snapshot();
  const claudeWhole=resolveClaudeWholeTask(claudeState.tasks ?? [],store.data.settings,claudeLights.selectedId);
  return {
    layout,
    device: {
      ...hardware.state,
      outputColorProfile: hardware.outputColorProfileStatus(),
      layoutModelId: getLayoutModel(),
      sideColor: sideSnapshot(agentSource()).color ?? (agentEnabled()&&sideSelected()?null:lastQuotaColor),
      storagePath: dataDir,
      storageWarning: store.warning,
      unmappedIndices: getKeyboardProfile(getLayoutModel()).unmappedIndices,
      autoConnecting: !hardware.state.connected && store.data.settings.autoConnect && !explicitDisconnect,
      connection: connectionRecovery.snapshot(hardware.state, store.data.settings.autoConnect && !explicitDisconnect),
      connectionPaused: explicitDisconnect,
      driverHandoff,
    },
    ambientLighting: ambientLighting.snapshot(store.data.settings.brightness,ambientSettings(),hardware.state),
    audio: audio.snapshot(store.data.settings.audio),
    bluetooth: bluetoothInput.snapshot(),
    native: nativePermissions(),
    connectionWake: connectionWake.snapshot(),
    playback,
    build,
    lightPower: {...lightPower.snapshot(store.data.settings), systemIdleAvailable},
    colors,
    previewColors,
    scenes: store.data.scenes.filter(scene => (scene.modelId ?? "air75-v3") === getLayoutModel()),
    settings: interfaceSettings(store.data.settings),
    claude: { ...claudeState, slots: claudeSlots(),
      lighting: agentLightingSnapshot('claude', claudeLights, claudeWhole),
      taskAction: store.data.settings.claudeTaskAction ?? "focusApp", active: agentSource()==="claude" },
    codex: { ...codexState, active: agentSource()==="codex", slots: slots(), lighting: agentLightingSnapshot('codex', codexLights, wholeTask), keys:codexKeysState(), adaptation:keyAdaptation.snapshot() },
    game: { ...game.snapshot(), recordWarning: recordWarnings.get(game.type) ?? null },
    trigger: { ...trigger.snapshot(), monitor: triggerMonitor, warning: triggerWarning },
    firmware: firmware.snapshot(hardware.state),
  };
}
// Typing Sounds (模拟声浪) pause coordination. On macOS AppHost.swift called
// typingSounds.setPaused(...) itself for dictation holds and microphone
// capture; on Windows both states live in this server, so the coordinator
// forwards typingPause/typingResume to HIDBridge when the computed reason
// changes. It stays dormant until the UI has talked to /api/typing once and
// the feature is enabled, so the fake helper (and any op-less environment)
// never sees a typing request.
const typingCoordination = { known: false, enabled: false, reason: null };
function typingPauseDesired() {
  if (codexGestures.held?.action === 'dictation') return 'dictation';
  const capture = audio.snapshot(store.data.settings.audio).capture;
  if (capture.enabled && capture.source === 'microphone') return 'recording';
  return null;
}
setInterval(() => {
  if (!typingCoordination.known || !typingCoordination.enabled || stopping || !hardware.child) return;
  const desired = typingPauseDesired();
  if (desired === typingCoordination.reason) return;
  const previous = typingCoordination.reason;
  typingCoordination.reason = desired;
  const request = desired ? hardware.request('typingPause', { reason: desired }) : hardware.request('typingResume');
  request.catch(() => {
    // A dead/unknown helper re-arms only on the next /api/typing call.
    typingCoordination.known = false;
    typingCoordination.reason = previous;
  });
}, 1000).unref();
async function output(input) {
  const wakeFrame = connectionWake.frame(hardware.state, hardware.transportEpoch);
  // Settings may redraw a static/paused work immediately after cancelling the
  // wake. Return its side zone before that redraw consumes the release ticket.
  if (!wakeFrame && wakeReleasePending) await handoffConnectionWakeSide();
  let out = wakeFrame ?? [...input];
  let nextCodexSlots = null, nextClaudeSlots = null;
  // Timers apply to the ordinary artwork/background. An enabled AI overlay is
  // rendered afterwards and remains visible until the mode is turned off.
  if (!wakeFrame && (lightPower.sleeping || playback.mode === 'agent')) out = blank();
  const source = wakeFrame ? null : agentLightingSource();
  if (source) {
    if (store.data.settings[`${source}LightMode`] === 'whole') await muteGameSide();
    if (source === "claude") {
      const tasks = claudeTasks();
      nextClaudeSlots = resolveClaudeSlots(tasks, store.data.settings);
      out = claudeLights.render(out, nextClaudeSlots, store.data.settings, tasks);
    }
    else {
      const snap = codex.snapshot();
      nextCodexSlots = resolveCodexSlots(snap);
      out = codexLights.render(out, nextCodexSlots, store.data.settings, snap.tasks ?? []);
    }
  }
  // A transient full-white welcome does not rewrite the user's saved dimmer.
  const brightness = wakeFrame ? 100 : ambientLighting.brightness(store.data.settings.brightness,ambientSettings(),hardware.state);
  const logicalColors = out.map(c => scaleColor(c, brightness / 100));
  const wireColors = hardware.outputColors(out, {brightness});
  const signature = wireColors.join("");
  if (signature === lastFrame) {
    // Distinct preview colours may quantize to the same device bytes.
    colors = logicalColors;
    previewColors = brightness === 0 ? blank() : [...out];
    // Equal colours can still represent different task identities.
    publishAgentOutput(source, nextCodexSlots, nextClaudeSlots, true);
    if (!wakeFrame) wakeReleasePending = null;
    await syncSideFrame(logicalColors);
    return;
  }
  const painted=await hardware.paint(out, {brightness});
  const reusedDeviceFrame=painted?.reusedCommittedFrame === true || painted?.skipped === true;
  colors = logicalColors;
  previewColors = brightness === 0 ? blank() : [...out];
  lastCommittedWire = {colors: wireColors, session: hardware.state.connectionSessionId,
    frameCommittedAt:Number.isFinite(painted?.frameCommittedAt) ? painted.frameCommittedAt : reusedDeviceFrame ? null : Date.now(),
    epoch: hardware.transportEpoch, modelId: getLayoutModel(), count: hardware.state.keyLedCount ?? 84};
  publishAgentOutput(source, nextCodexSlots, nextClaudeSlots, reusedDeviceFrame);
  if (!wakeFrame) wakeReleasePending = null;
  lastFrame = signature;
  playback.framesSent++;
  const now = performance.now();
  frameTimes.push(now);
  frameTimes = frameTimes.filter((t) => now - t < 2000);
  playback.fps = Math.round((frameTimes.length / 2) * 10) / 10;
  await syncSideFrame(logicalColors);
}
function publishAgentOutput(source, codexSlots, claudeSlots, reusedCommittedFrame = false) {
  if (!source || !lastCommittedWire) { agentOutputReceipt = null; return; }
  if (codexSlots !== null) publishedCodexSlots = codexSlots;
  if (claudeSlots !== null) publishedClaudeSlots = claudeSlots;
  agentOutputReceipt = {source, connectionSessionId:lastCommittedWire.session, transportEpoch:lastCommittedWire.epoch,
    mode:store.data.settings[`${source}LightMode`] === 'whole' ? 'whole' : 'keys', bindingEpoch:keyBindingEpoch,
    frameCommittedAt:lastCommittedWire.frameCommittedAt,reusedCommittedFrame};
}
function invalidateLightingCache({preserveSide = false} = {}) {
  previewColors = blank();
  if (!preserveSide) gameSideMuted = false;
  sideSync.bucket = null;
  sideSync.at = -Infinity;
  lastQuotaColor = null;
  quotaChanged = -Infinity;
  lastFrame = "";
  lastCommittedWire = null;
  agentOutputReceipt = null;
  if (!preserveSide && agentSideReceipt) agentSideReceipt = {...agentSideReceipt,signature:null};
}
function cancelConnectionWake(reason) {
  if (reason === 'userAction' && reconnectPlayback) {
    const saved = reconnectPlayback;
    // An explicit new action wins over the deferred pre-unplug intent.
    // Preserve its frozen position before pause/settings interprets the action.
    if (saved.modelId === getLayoutModel() && saved.mode === playback.mode) {
      started = performance.now() - saved.elapsed;
      playback.elapsed = saved.elapsed;
    }
    reconnectPlayback = null;
  }
  const ticket = connectionWake.current;
  if (connectionWake.cancel(reason)) {
    wakeReleasePending = ticket;
    invalidateLightingCache({preserveSide:true});
  }
}
function observeConnectionFailure(error) {
  if (error?.code === 'DEVICE_NOT_FOUND' || hardware.state.errorCode === 'DEVICE_NOT_FOUND')
    connectionWake.absent();
}
async function beginConnectionWake(context) {
  const ticket = connectionWake.begin(hardware.state, hardware.transportEpoch, context);
  if (!ticket) return false;
  ticket.recoveryScope={session:ticket.sessionId,epoch:ticket.epoch,profile:ticket.profile};
  ticket.recoveryScope.restorations=hardware.restorationVersion(ticket.recoveryScope);
  wakeReleasePending = null;
  invalidateLightingCache();
  try {
    // arm() preserves/validates the original keyboard settings and recovery.
    // Avoid activate(): this introduction must not change ordinary timers.
    await hardware.arm({connectionWake:true});
    // The native wake transaction has already silenced both side zones.
    // Keep that ownership until the next ordinary mode restores or keeps it.
    gameSideMuted = true;
    if (!connectionWake.matches(ticket, hardware.state, hardware.transportEpoch))
      throw Object.assign(new Error('键盘连接已改变，启动灯效已停止。'), {code:'SESSION_CHANGED'});
    // Finish the initial verified blackout before starting the animation clock;
    // first-paint readback latency must not skip the two opening corner lights.
    await output(blank());
    // Input maintenance can still need one-time keymap reads on this USB
    // attachment. Start the choreography in tickConnectionWake after those
    // reads, so preparation cannot consume the opening corner sequence.
    return true;
  } catch(error) {
    cancelConnectionWake('outputFailed');
    playback.lastError = error.message;
    await resumeAgentAfterWakeFailure(error,ticket.recoveryScope);
    throw error;
  }
}
async function resumeAgentAfterWakeFailure(error,scope) {
  // Resume an enabled AI mode only after native explicitly verified rollback.
  // Uncertain or deferred restoration stays stopped with its original journal.
  if(!scope)return;
  const key=recoveryScopeKey(scope);
  const rollbackReported=Boolean(error?.protocolDetail?.includes('Original lighting was restored and verified.'));
  // Recovery preceding this failure cannot acknowledge it. Only a later
  // complete receipt for this exact USB connection and profile may clear it.
  wakeFailureBarriers.set(key,{...scope,restorations:hardware.restorationVersion(scope),rollbackReported});
  await reconcileHardwareError();
  syncAggregateObservation();
  if (!rollbackReported || scope.session!==hardware.state.connectionSessionId || scope.epoch!==hardware.transportEpoch ||
      scope.profile!==(hardware.state.lightingProfile??0) ||
      !hardware.state.connected || hardware.state.readOnly === true || hardware.state.armed ||
      hardware.state.recoveryPending || hardware.state.needsRestore || hardware.state.boardSleepLease?.pending) return;
  wakeFailureBarriers.delete(key);syncAggregateObservation();
  if (!agentEnabled() || integrationsSuspended || explicitDisconnect || driverHandoff || stopping || applicationUpdating) return;
  const message = playback.lastError;
  try { await reconcileAgentLighting(); }
  catch { await reconcileHardwareError(); }
  finally { playback.lastError = message; }
}
async function settleConnectedOutput({automatic = false} = {}) {
  if (await resumeReconnectPlayback()) { /* Previous scene is ready. */ }
  else if (pendingSceneRestore) await restorePendingScene();
  else if (playback.mode === 'game') {
    await activate();
    await muteGameSide();
    await output(game.render());
  } else if (automatic && playback.playing) await activate();
  else await reconcileAgentLighting({resumeSuspended:!automatic});
}
function hasOrdinaryLighting() {
  return ['static','animation','paused','game','agent'].includes(playback.mode) ||
    playback.mode === 'trigger' && trigger.armed ||
    playback.mode === 'audio' && Boolean(audio.session);
}
async function handoffConnectionWakeSide() {
  if (!hasOrdinaryLighting()) return;
  const source = agentLightingSource();
  if (!['game','trigger','audio','agent'].includes(playback.mode) &&
      !(source && store.data.settings[`${source}LightMode`] === 'whole') && !lightPower.sleeping)
    await restoreGameSide();
}
async function withWakeHandoffRecovery(ticket, action) {
  // The animation releases its current ticket before handing output to the
  // next owner. Retain the original scope through every fallible handoff step.
  const prior = wakeHandoffInProgress;
  wakeHandoffInProgress = true;
  try {
    // Task-side colors belong to the regular side-only update in tick(), after
    // this transaction ends. Its failures must not roll back a healthy new
    // main owner or manufacture another whole-keyboard startup barrier.
    return await action();
  }
  catch(error) {
    await resumeAgentAfterWakeFailure(error,ticket.recoveryScope);
    throw error;
  }
  finally {wakeHandoffInProgress=prior;}
}
async function releaseCancelledWake() {
  const ticket = wakeReleasePending;
  wakeReleasePending = null;
  if (!ticket || connectionWake.active || ticket.sessionId !== hardware.state.connectionSessionId ||
      ticket.epoch !== hardware.transportEpoch || ticket.profile !== (hardware.state.lightingProfile??0) ||
      !hardware.state.connected || !hardware.state.armed) return;
  await withWakeHandoffRecovery(ticket,async()=>{
    await settleConnectedOutput(ticket.context);
    await handoffConnectionWakeSide();
    if (['static','paused'].includes(playback.mode) && hardware.state.armed)
      await output(playback.mode === 'paused' ? renderAnimation(baseColors, animation, playback.elapsed ?? 0) : baseColors);
    else if (!hasOrdinaryLighting() && hardware.state.armed) {
      await hardware.restore();
      invalidateLightingCache();
      colors = blank();
    }
  });
}
async function tickConnectionWake() {
  const ticket = connectionWake.current;
  if (!ticket) return false;
  if (!connectionWake.matches(ticket, hardware.state, hardware.transportEpoch) || !hardware.state.armed) {
    cancelConnectionWake('sessionChanged');
    return false;
  }
  if (ticket.started === null && !connectionWake.start(ticket, hardware.state, hardware.transportEpoch))
    return false;
  const finishing = connectionWake.elapsed() >= AIR_CONNECTION_WAKE_DURATION_MS;
  await output(blank());
  if (!connectionWake.matches(ticket, hardware.state, hardware.transportEpoch) || !hardware.state.armed) {
    cancelConnectionWake('sessionChanged');
    return true;
  }
  // Complete only after a frame sampled at/after the end has been committed.
  // A slow ACK for an earlier tail frame must not skip the verified blackout.
  if (finishing) {
    const context = connectionWake.handoff();
    await withWakeHandoffRecovery(ticket,async()=>{
      invalidateLightingCache({preserveSide:true});
      await settleConnectedOutput(context);
      await handoffConnectionWakeSide();
      if (['static','paused'].includes(playback.mode) && hardware.state.armed)
        await output(playback.mode === 'paused' ? renderAnimation(baseColors, animation, playback.elapsed ?? 0) : baseColors);
      // An idle/native keyboard belongs to its original firmware lighting,
      // whereas an existing Lab scene or AI mode resumes through its own path.
      if (!hasOrdinaryLighting() && hardware.state.armed) {
        await hardware.restore();
        invalidateLightingCache();
        colors = blank();
      }
      if (ticket.sessionId !== hardware.state.connectionSessionId || ticket.epoch !== hardware.transportEpoch || ticket.profile !== (hardware.state.lightingProfile??0) || !hardware.state.connected)
        connectionWake.cancel('sessionChanged');
      else connectionWake.complete();
    });
  }
  return true;
}
function rememberReconnectPlayback() {
  if(reconnectPlayback || explicitDisconnect || !['static','animation','paused'].includes(playback.mode)) return;
  reconnectPlayback={modelId:getLayoutModel(),mode:playback.mode,playing:playback.playing,
    elapsed:playback.playing ? performance.now()-started : playback.elapsed??0};
}
async function resumeReconnectPlayback() {
  const saved=reconnectPlayback;
  if(!saved)return false;
  if(saved.modelId!==getLayoutModel()){reconnectPlayback=null;return false;}
  await activate();
  started=performance.now()-saved.elapsed;
  playback={...playback,mode:saved.mode,playing:saved.playing,elapsed:saved.elapsed,lastError:null,editorId:undefined};
  await output(saved.mode==='static'?baseColors:renderAnimation(baseColors,animation,saved.elapsed));
  reconnectPlayback=null;
  return true;
}
async function reconcileHardwareError() {
  try {
    await hardware.status();
  } catch {
    hardware.state.connected = false;
    hardware.state.armed = false;
  }
  if (!hardware.state.connected || !hardware.state.armed)
    invalidateLightingCache();
}
async function activate() {
  if (hardware.state.readOnly === true)
    throw new Error(hardware.state.errorCode === 'UNSUPPORTED_FIRMWARE' ? '请检查 NuPhy Lab 更新后重试。' : '正在重新连接键盘，请稍候。');
  if (hardware.state.capabilities?.perKey === false)
    throw new Error('请前往 NuPhyIO 更新键盘固件后重试。');
  integrationsSuspended = false;
  if (!hardware.state.armed) invalidateLightingCache();
  await hardware.arm();
  if (lightSleepStarted !== null) { started += performance.now() - lightSleepStarted; lightSleepStarted = null; }
  lightPower.wake();
  lastFrame = "";
  playback.lastError = null;
}
async function updateSide(args,agent=false) {
  // A new write invalidates the old receipt, including a failed write whose
  // native rollback cannot be confirmed. Keep its identity for later restore.
  if(agentSideReceipt)agentSideReceipt={...agentSideReceipt,signature:null};
  let result;
  try { result = await hardware.request("side", {...args,expectedProfile:hardware.state.lightingProfile??0}); }
  catch(error) { error[sideOperationFailure]=true; throw error; }
  if(!agent)agentSideReceipt=null;
  if (result.state) hardware.state.state = result.state;
  return result;
}
async function muteGameSide() {
  if (gameSideMuted) return;
  // Windows keeps the side strip linked to the painted frame instead of
  // muting it (see the side-sync contract and tests). The verified
  // connection-wake transaction claims side ownership directly in
  // beginConnectionWake; its release path restores the retained lighting
  // through restoreGameSide below.
  if (process.platform === 'win32') return;
  await updateSide({ color: "#000000", brightness: 0 });
  gameSideMuted = true;
  lastQuotaColor = null;
}
async function restoreGameSide() {
  if (!gameSideMuted) return;
  if (hardware.state.connected) await updateSide({ restore: true });
  gameSideMuted = false;
  lastQuotaColor = null;
  quotaChanged = -Infinity;
}
// Side-light linkage: the side strip follows the painted frame instead of being
// muted while software owns the keyboard. The strip is a whole zone (static
// mode, one colour, one brightness), so each throttled update paints the
// frame's average lit colour at a brightness that tracks the frame's luma.
// Writes ride the same serialized hardware queue as paint and stay best-effort:
// a failed sync is retried on a later frame, never rolled back.
const sideSync = { bucket: null, at: -Infinity };
const SIDE_SYNC_INTERVAL = 600;
function frameSideTarget(out) {
  let r = 0, g = 0, b = 0, lit = 0;
  for (const color of out) {
    if (!color || color === "#000000") continue;
    r += parseInt(color.slice(1, 3), 16);
    g += parseInt(color.slice(3, 5), 16);
    b += parseInt(color.slice(5, 7), 16);
    lit++;
  }
  // No lit pixels means nothing to link; the caller decides whether the
  // darkness is an explicit blackout or the board's own lighting showing.
  if (!lit) return null;
  const average = [r, g, b].map((v) => Math.round(v / lit));
  const luma = (0.2126 * average[0] + 0.7152 * average[1] + 0.0722 * average[2]) / 255;
  const base = store.data.settings.brightness ?? 70;
  const brightness = Math.min(100, Math.max(10, Math.round(base * (0.35 + 0.65 * luma))));
  return { color: "#" + average.map((v) => v.toString(16).padStart(2, "0")).join(""), brightness };
}
async function syncSideFrame(out) {
  try {
    if (!hardware.state.connected || !hardware.state.armed) return;
    // Quota ownership follows the quota feature's own contract: whenever the
    // mode allows quota writes, the strip stays quota-owned even while a cadence
    // window or missing data defers the next colour. Quota restores the strip
    // itself; game, trigger, audio and agent modes hand the strip to the sync.
    const quotaAllowed = !["game", "trigger", "audio", "agent"].includes(playback.mode);
    if (store.data.settings.quotaSideEnabled && quotaAllowed) return;
    let target = frameSideTarget(out);
    if (!target) {
      // An all-dark frame has nothing to link: leave the board's own side
      // lighting showing through instead of killing the strip. Only the
      // explicit sleep blackout may write darkness to the strip.
      if (!lightPower.sleeping) return;
      target = { color: "#000000", brightness: 0 };
    }
    const bucket = target.color + "/" + Math.round(target.brightness / 10);
    if (bucket === sideSync.bucket) return;
    if (performance.now() - sideSync.at < SIDE_SYNC_INTERVAL) return;
    const result = await hardware.request("sideSync", target);
    if (result.state) hardware.state.state = result.state;
    sideSync.bucket = bucket;
    sideSync.at = performance.now();
  } catch {
    sideSync.bucket = null;
  }
}
function queueDisabledAgentOutput({whole = playback.mode==='agent'} = {}) {
  const scope={session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:hardware.state.lightingProfile??0};
  const key=JSON.stringify(scope), pending=agentOffOutputPending.get(key);
  if (pending) pending.whole ||= whole;
  else agentOffOutputPending.set(key,{...scope,whole});
}
async function finishDisabledAgentOutput() {
  // Another Mac/Win profile can acquire its own output while this one waits.
  // Keep both intents; a USB replacement instead uses its native journals.
  for (const [key,pending] of agentOffOutputPending)
    if (pending.session!==hardware.state.connectionSessionId || pending.epoch!==hardware.transportEpoch) agentOffOutputPending.delete(key);
  const key=JSON.stringify({session:hardware.state.connectionSessionId,epoch:hardware.transportEpoch,profile:hardware.state.lightingProfile??0});
  const ticket=agentOffOutputPending.get(key);
  if (!ticket) return;
  if (!hardware.state.connected || hardware.state.readOnly) return;
  if (agentEnabled() && !sideSelected()) {
    agentOffOutputPending.delete(key);return;
  }
  // These newer outputs own both the main canvas and the muted side zone.
  // The old AI return must not restore either zone underneath them.
  if(hardware.state.armed && ['game','trigger','audio'].includes(playback.mode)) {
    agentOffOutputPending.delete(key);return;
  }
  let error;
  try { await releaseAgentSide(); } catch(failure) { error=failure; }
  if (playback.mode==='agent') {
    ticket.whole=true;
    try { await stop({resumeAgent:false,expectedProfile:ticket.profile}); } catch(failure) { error=failure; }
  } else if (ticket.whole && playback.mode==='idle') {
    // stop() relinquishes its UI mode before the native restore completes.
    // Retain that ownership until a later restore is actually confirmed.
    try {
      if (hardware.state.armed || hardware.state.recoveryPending || hardware.state.needsRestore) await hardware.restore({expectedProfile:ticket.profile});
      invalidateLightingCache();colors=blank();
    } catch(failure) { error=failure; }
  } else if (hardware.state.armed && ['static','animation','paused'].includes(playback.mode)) {
    ticket.whole=false; // A newly started work owns the main zone now.
    // Whole-task mode muted the side zone over an ordinary work. Off must
    // return that zone even if releasing a held command failed earlier.
    if (!lightPower.sleeping) try { await restoreGameSide(); } catch(failure) { error??=failure; }
    if (['static','paused'].includes(playback.mode)) {
      try {
        lastFrame='';
        await output(playback.mode==='paused'?renderAnimation(baseColors,animation,playback.elapsed??0):baseColors);
      } catch(failure) { error=failure; }
    }
  }
  if (error) throw error; // Keep the cleanup intent for the next connected tick.
  if (agentOffOutputPending.get(key)===ticket) agentOffOutputPending.delete(key);
  if (agentEnabled() && sideSelected()) {integrationsSuspended=false;resetAggregateObservation();}
}
async function disableTrigger() {
  const wasGlobal = triggerMonitor === "global";
  trigger.cancel();
  triggerGeneration++;
  triggerMonitor = "off";
  triggerWarning = null;
  // Disable local dispatch first, including already queued native events.
  if (wasGlobal && hardware.child) {
    try { await hardware.request("triggerMonitor", { enabled: false }); }
    catch (error) { triggerWarning = "按键监听停止未确认：" + error.message; }
  }
}
async function fireTrigger(code, at = performance.now()) {
  if (playback.mode !== "trigger" || !trigger.armed || !hardware.state.connected)
    return trigger.snapshot();
  const cross=trigger.snapshot().config.effect==='cross';
  if(cross){
    lightPower.activity();
    lightPower.update(store.data.settings);
    if(lightPower.sleeping)return trigger.snapshot();
  }
  if (trigger.fire(at,code)) {
    if(!cross)lightPower.wake();
    playback.playing = true;
    await output(trigger.render(performance.now()));
  }
  return trigger.snapshot();
}
async function stop({restore = true, resumeAgent = true, expectedProfile, recoverCurrentProfile = false} = {}) {
  cancelConnectionWake('stopped');
  delete playback.editorId;
  audio.stop();
  let keyReleaseError;
  try { await codexGestures.release(); } catch(error) { keyReleaseError=error; }
  lightPower.wake();
  lightSleepStarted = null;
  await disableTrigger();
  integrationsSuspended = true;
  playback.playing = false;
  playback.mode = "idle";
  game.status = "idle";
  suspendedScene = null;
  pendingSceneRestore = false;
  lastFrame = "";
  const keepAgent = resumeAgent && agentEnabled() && !stopping && !applicationUpdating && !driverHandoff && !explicitDisconnect;
  if (restore && (!keepAgent || sideSelected())) await hardware.restore({expectedProfile,currentProfile:recoverCurrentProfile});
  playback.lastError = null;
  invalidateLightingCache();
  colors = blank();
  // Internal scene/audio/game stops must not silently turn an active AI mode
  // into stock lighting. Explicit Restore disables the mode before this path.
  if (keepAgent) await startAgentLighting();
  if (keyReleaseError && restore) throw keyReleaseError;
  return hardware.state;
}
async function startAgentLighting() {
  if(sideSelected()) {
    // Side status never arms/clears the main RGB canvas or takes task keys.
    if(playback.mode==='agent') queueDisabledAgentOutput({whole:true});
    await finishDisabledAgentOutput();
    integrationsSuspended=false;
    await syncAgentSide();return;
  }
  // Task status has exclusive ownership: cancel capture, game and trigger
  // dispatch before sending the first status frame. Keep saved artwork intact.
  audio.stop();
  await disableTrigger();
  game.status = 'idle';
  suspendedScene = null;
  pendingSceneRestore = false;
  playback = {...playback, mode:'agent', playing:false, elapsed:0};
  integrationsSuspended = false;
  publishedCodexSlots = null;
  if (!hardware.state.connected || explicitDisconnect || hardware.state.capabilities?.perKey === false) return;
  await activate();
  await muteGameSide();
  await output(blank());
}
async function reconcileAgentLighting({resumeSuspended = false, replaceSpecialOutput = false} = {}) {
  if (!agentEnabled() || explicitDisconnect || driverHandoff || applicationUpdating ||
      (!resumeSuspended && integrationsSuspended) || (!replaceSpecialOutput && ['game', 'trigger'].includes(playback.mode))) return false;
  if(sideSelected()){await startAgentLighting();return true;}
  if (['static', 'animation', 'paused', 'audio'].includes(playback.mode)) {
    // Enabling the mode overlays the current work; it must not reset its
    // clock, frames, pause position or native audio-capture session.
    integrationsSuspended = false;
    if (hardware.state.connected && hardware.state.capabilities?.perKey !== false) {
      if (!hardware.state.armed) await activate();
      if (['static', 'paused'].includes(playback.mode))
        await output(playback.mode === 'paused' ? renderAnimation(baseColors, animation, playback.elapsed ?? 0) : baseColors);
    }
    return true;
  }
  await startAgentLighting();
  return true;
}
async function setAgentMode(source, enabled, {repairEmptyCustom = false} = {}) {
  if (!['codex', 'claude'].includes(source) || typeof enabled !== 'boolean') throw new Error('AI 模式设置无效');
  codexSetupRevision++;
  if (enabled) await refreshBluetooth(true);
  const settings={agentSource:source,codexEnabled:enabled && source === 'codex',claudeEnabled:enabled && source === 'claude',
    codexKeyAdaptation:enabled,
    ...(repairEmptyCustom && enabled && source === 'codex' && store.data.settings.codexTaskSource === 'custom' && !store.data.settings.slotIds?.some(Boolean)
      ? {codexTaskSource:'recent'} : {})};
  const changed=Object.entries(settings).some(([key,value])=>store.data.settings[key]!==value);
  if (changed) await command({op:'settings',settings});
  else {
    if (enabled) await reconcileAgentLighting({resumeSuspended:true,replaceSpecialOutput:true});
    else if (playback.mode === 'agent') await stop({resumeAgent:false});
    await syncKeyAdaptation();
    syncAggregateObservation();await syncAgentSide();
  }
  if (enabled && explicitDisconnect && !bluetoothOnly()) { try { await command({op:'connect'}); } catch {} }
  if (!enabled && hardware.state.connected) await hardware.status();
  return {source,enabled:agentEnabled(),adaptation:keyAdaptation.snapshot()};
}
async function persistGameScore() {
  if (game.bestScore <= (store.data.gameBestScores[game.type] ?? 0)) return;
  if (performance.now() < (recordRetryAt.get(game.type) ?? 0)) return;
  try {
    await store.bestScore(game.bestScore, game.type);
    recordWarnings.delete(game.type);
    recordRetryAt.delete(game.type);
  } catch {
    recordWarnings.set(game.type, "本局可继续，最高纪录暂未保存到磁盘。");
    recordRetryAt.set(game.type, performance.now() + 30000);
  }
}
async function restorePendingScene() {
  if (!pendingSceneRestore || !hardware.state.connected) return;
  const suspended = integrationsSuspended;
  try {
    await activate();
    if (playback.mode === 'agent') await muteGameSide();
    started = performance.now() - (playback.elapsed ?? 0);
    await output(renderAnimation(baseColors, animation, playback.elapsed ?? 0));
    pendingSceneRestore = false;
  } finally {
    integrationsSuspended = suspended;
  }
}
async function pauseGame(paused) {
  if (!["running", "paused"].includes(game.status)) return game.snapshot();
  const shouldPause = paused ?? game.status === "running";
  if (shouldPause) {
    game.status = "paused";
    playback.playing = false;
  } else {
    await activate();
    await muteGameSide();
    game.status = "running";
    playback.playing = true;
    lastGameTick = performance.now();
    await output(game.render());
  }
  return game.snapshot();
}
async function tick() {
  if (busy || stopping || applicationUpdating) return;
  busy = true;
  try {
    if (audio.expired()) {
      const error=audio.error ?? "captureStopped";
      try {await stop();} finally {audio.stop(error);}
    }
    const prioritizeUSB = connectionRecovery.due(hardware.state, !explicitDisconnect && store.data.settings.autoConnect);
    if (!prioritizeUSB) {
      await refreshBluetooth();
      await syncKeyAdaptation();
    }
    if (!hardware.state.connected || hardware.state.readOnly === true) {
      cancelConnectionWake('connectionLost');
      rememberReconnectPlayback();
      if (audio.session) {audio.stop("keyboardDisconnected");playback.playing=false;playback.mode="idle";}
      lastGameTick = performance.now();
      invalidateLightingCache();
      if (trigger.armed) {
        await disableTrigger();
        playback.playing = false;
        colors = blank();
        integrationsSuspended = true;
        triggerWarning = "键盘连接已断开，请重新连接后启用触发。";
      }
      if (game.status === "running" && playback.mode === "game") {
        game.status = "paused";
        playback.playing = false;
      }
      if (connectionRecovery.due(hardware.state, !explicitDisconnect && store.data.settings.autoConnect)) {
        lastStatusCheck = performance.now();
        connectionRecovery.begin();
        try {
          await hardware.connect({connectionWake:connectionWake.available});
          await identifiedKeyboard();
          void firmware.refresh();
          invalidateLightingCache();
          if (hardware.state.capabilities?.perKey !== false) {
            playback.lastError = null;
            if (!await beginConnectionWake({automatic:true})) await settleConnectedOutput({automatic:true});
          }
        } catch(error) { observeConnectionFailure(error); }
        finally { connectionRecovery.finish(hardware.state); }
      }
      // USB takeover reaches its first frame before input-service maintenance;
      // synchronize shortcuts now, while the connection animation is running.
      if (prioritizeUSB) {
        await refreshBluetooth();
        await syncKeyAdaptation();
      }
      return;
    }
    void firmware.refresh();
    await releaseCancelledWake();
    if (await tickConnectionWake()) return;
    try { await syncAgentSide(); }
    catch(error) {
      // A side-only failure must not stop a healthy main animation/audio
      // session. Confirm its lease survived before continuing ordinary frames.
      await reconcileHardwareError();
      if (!error[sideOperationFailure] || !hardware.state.connected || hardware.state.readOnly ||
          hasOrdinaryLighting() && !hardware.state.armed) throw error;
      playback.lastError=error.message;
    }
    if(startupRecoveryBlocked()) {
      if(performance.now()-lastStatusCheck>4000) {lastStatusCheck=performance.now();await hardware.status();}
      return;
    }
    if (hardware.state.capabilities?.perKey === false) {
      if (performance.now() - lastStatusCheck > 4000) {
        lastStatusCheck = performance.now();
        await hardware.status();
      }
      return;
    }
    if (hardware.state.armed && playback.mode !== "idle") {
      const now = performance.now();
      if (store.data.settings.lightIdleMs > 0 && now - lastIdlePoll >= 500) {
        lastIdlePoll = now;
        try {
          const idle = await hardware.request("systemIdle");
          systemIdleAvailable = Number.isFinite(idle.idleMs) && idle.idleMs >= 0;
          if (systemIdleAvailable) lightPower.observeSystemIdle(idle.idleMs);
        } catch { systemIdleAvailable = false; }
      }
      if (agentEnabled() && !sideSelected() && !agentLightingSource()) {
        const watched = agentSource() === "claude"
          ? (store.data.settings.claudeLightMode === "whole"
              ? [resolveClaudeWholeTask(claudeTasks(),store.data.settings,claudeLights.selectedId)] : claudeSlots())
          : (store.data.settings.codexLightMode === "whole"
              ? [resolveWholeTask(codex.snapshot().tasks ?? [],store.data.settings,codexLights.selectedId)] : slots());
        lightPower.observeCodex(JSON.stringify(watched.map(t=>t && [t.id,t.status,t.pendingKind])));
      }
      lightPower.update(store.data.settings);
      if(playback.mode === "audio") audio.suspend(lightPower.sleeping);
      if (lightPower.sleeping) {
        lightSleepStarted ??= performance.now();
        lastGameTick = performance.now();
        if (trigger.armed) { trigger.render(performance.now()); playback.playing = trigger.flashing; }
        if(!sideSelected()||!agentEnabled())await muteGameSide();
        await output(blank());
        if (performance.now() - lastStatusCheck > 4000) { lastStatusCheck = performance.now(); await hardware.status(); }
        return;
      }
      if (lightSleepStarted !== null) {
        started += performance.now() - lightSleepStarted;
        lastGameTick = performance.now();
        lightSleepStarted = null;
        if (!["game", "trigger", "audio", "agent"].includes(playback.mode)) await restoreGameSide();
        lastFrame = "";
        if (["static", "paused"].includes(playback.mode)) await output(playback.mode === 'paused' ? renderAnimation(baseColors, animation, playback.elapsed ?? 0) : baseColors);
      }
    }
    if (playback.mode === "trigger" && trigger.armed) {
      if (!hardware.state.armed) await activate();
      await muteGameSide();
      await output(trigger.render(performance.now()));
      playback.playing = trigger.flashing;
    } else if (playback.mode === "audio" && audio.session) {
      await output(audio.render(store.data.settings.audio));
    } else if (playback.playing) {
      if (!hardware.state.armed) await activate();
      let frame;
      if (playback.mode === "game") {
        await muteGameSide();
        if (game.status === "running" || game.flashing) {
          const now = performance.now();
          game.tick(now - lastGameTick);
          lastGameTick = now;
          await persistGameScore();
        }
        frame = game.render();
        if (["over", "won"].includes(game.status)) playback.playing = game.flashing;
      } else {
        const elapsed = performance.now() - started;
        frame = renderAnimation(baseColors, animation, elapsed);
        if (elapsed >= animationDuration(animation)) {
          playback.playing = false;
          playback.mode = "paused";
          playback.elapsed = elapsed;
        }
      }
      await output(frame);
    } else if (hardware.state.armed && (agentLightingSource() || ambientSettings().enabled && ['static','paused'].includes(playback.mode)))
      await output(playback.mode === 'paused' ? renderAnimation(baseColors, animation, playback.elapsed ?? 0)
        : playback.mode === 'static' ? baseColors : blank());
    else if (ambientSettings().enabled && hardware.state.armed && playback.mode === 'game')
      await output(game.render()); // A paused game fades without advancing its state.
    if (performance.now() - lastStatusCheck > 4000) {
      lastStatusCheck = performance.now();
      await hardware.status();
    }
    if (
      store.data.settings.quotaSideEnabled && !(agentEnabled()&&sideSelected()) &&
      !["game", "trigger", "audio", "agent"].includes(playback.mode) &&
      !(agentLightingSource() && store.data.settings[`${agentSource()}LightMode`] === 'whole') &&
      !integrationsSuspended &&
      hardware.state.connected &&
      performance.now() - quotaChanged > 60000
    ) {
      const quota = codex.snapshot().quota;
      const buckets =
        quota?.available && !quota.stale ? (quota.buckets ?? []) : [];
      const bucket = buckets.find((b) => b.id === "codex") ?? buckets[0];
      const remaining = Math.min(
        ...(bucket?.windows ?? [])
          .filter((w) => Number.isFinite(w.remainingPercent))
          .map((w) => w.remainingPercent),
      );
      if (Number.isFinite(remaining)) {
        const color =
          remaining <= 10 ? "#c86d6d" : remaining <= 30 ? "#d6ac60" : "#6f9e85";
        if (color !== lastQuotaColor) {
          await updateSide({ color, brightness: 50 });
          lastQuotaColor = color;
        }
        quotaChanged = performance.now();
      } else if (lastQuotaColor) {
        await updateSide({ restore: true });
        lastQuotaColor = null;
        quotaChanged = performance.now();
      }
    }
  } catch (e) {
    const failedWakeScope = connectionWake.current?.recoveryScope ?? wakeReleasePending?.recoveryScope;
    cancelConnectionWake('outputFailed');
    playback.lastError = e.message;
    const audioFailed = playback.mode === 'audio';
    if (audioFailed) audio.suspend(true);
    await reconcileHardwareError();
    if (audioFailed) {
      audio.stop(hardware.state.connected ? 'lightingFailed' : 'keyboardDisconnected');
      playback.mode='idle';playback.playing=false;
    }
    if (!hardware.state.connected || hardware.state.readOnly === true) rememberReconnectPlayback();
    if (playback.mode === "trigger") {
      await disableTrigger().catch(() => {});
      playback.playing = false;
      colors = blank();
      integrationsSuspended = true;
      triggerWarning = "灯效输出中断，请重新启用触发。";
    } else if (playback.mode === "game" && game.status === "running") {
      game.status = "paused";
      playback.playing = false;
    } else if (hardware.state.connected) playback.playing = false;
    if (failedWakeScope) await resumeAgentAfterWakeFailure(e,failedWakeScope);
  } finally {
    busy = false;
  }
}
const timer = startFrameLoop(tick);
async function serialized(fn) {
  const run = async () => {
    if (stopping) throw new Error("软件正在退出");
    while (busy) await new Promise((r) => setTimeout(r, 10));
    if (stopping) throw new Error("软件正在退出");
    busy = true;
    try {
      return await fn();
    } catch (error) {
      const failedWakeScope = connectionWake.current?.recoveryScope ?? wakeReleasePending?.recoveryScope;
      cancelConnectionWake('outputFailed');
      await reconcileHardwareError();
      if (playback.mode === "trigger" && (!hardware.state.armed || !hardware.state.connected)) {
        await disableTrigger().catch(() => {});
        playback.playing = false;
        colors = blank();
        playback.lastError = error.message;
        triggerWarning = "灯效输出中断，请重新启用触发。";
        integrationsSuspended = true;
      }
      if (playback.mode === "audio" && (!hardware.state.armed || !hardware.state.connected)) {
        audio.stop(hardware.state.connected ? "lightingFailed" : "keyboardDisconnected");playback.mode="idle";playback.playing=false;integrationsSuspended=true;
      }
      if (playback.mode === "game" && (!hardware.state.armed || !hardware.state.connected)) {
        if (game.status === "running") game.status = "paused";
        playback.playing = false;
      }
      if(failedWakeScope && error.hardwareOperation) {
        playback.lastError=error.message;
        await resumeAgentAfterWakeFailure(error,failedWakeScope);
      }
      throw error;
    } finally {
      busy = false;
    }
  };
  const result = commandTail.then(run, run);
  commandTail = result.catch(() => {});
  return result;
}
async function command(req) {
  const editorId=typeof req.editorId==='string' && req.editorId.length<=80 ? req.editorId || undefined : undefined;
  if(editorId && req.connectionSessionId!==undefined && req.connectionSessionId!==hardware.state.connectionSessionId)
    throw new Error('键盘连接已更改，请重新打开作品。');
  const feature = ['preview','play','triggerArm','audioStart','nativeLighting'].includes(req.op) ? 'studio'
    : ['gameStart','gameRestart','gameSelect'].includes(req.op) ? 'game' : null;
  if (feature && !store.data.settings.sidebarFeatures.includes(feature))
    throw new Error('请先在功能中心添加此功能。 / Add this tool in Feature Center first.');
  if(applicationUpdating && req.op !== 'prepareAppUpdate') throw new Error('正在安装更新，请稍候。');
  if (['disconnect','stop','restore','pause','play','preview','nativeLighting','gameStart','gameRestart','gameSelect','gamePause','gameStop',
    'triggerArm','triggerStop','audioStart','audioStop','agentMode','confirmFunctionKeyRecovery','codexAdaptDriver','prepareFirmwareUpdate','prepareAppUpdate'].includes(req.op))
    cancelConnectionWake('userAction');
  if(['disconnect','stop','restore','play','preview','nativeLighting','gameStart','triggerStart','audioStart','prepareFirmwareUpdate','prepareAppUpdate'].includes(req.op)) reconnectPlayback=null;
  if(bluetoothOnly() && ['audioStart','preview','play','triggerArm','gameStart','lightWake','codexWake','checkFirmware','prepareFirmwareUpdate'].includes(req.op))
    throw new Error('蓝牙模式保留 Codex 快捷键；灯光播放与固件设置请使用 USB 有线连接。');
  if (["preview", "play", "gameInput", "gameStart", "gamePause", "triggerKey", "codexAction", "codexSelect", "codexSlot",
    "claudeAction", "claudeSelect", "claudeSlot"].includes(req.op)) lightPower.activity();
  switch (req.op) {
    case "nativeLighting": {
      if (!hardware.state.connected) throw new Error("请先连接键盘");
      if (!hardware.state.capabilities?.mainWholeZone) throw new Error("当前键盘未开放原生灯效控制。");
      if (agentEnabled()) throw new Error(agentSource() === 'claude' ? '请先关闭 Claude Code 模式，再使用原生灯效。' : '请先关闭 Codex 模式，再使用原生灯效。');
      await stop({restore:false,resumeAgent:false});
      const result = await hardware.request("nativeLighting", {
        mode:req.mode, brightness:req.brightness, speed:req.speed,
        ...(req.color !== undefined ? {color:req.color} : {}),
      });
      await hardware.status();
      const frame = await hardware.request("readColors");
      colors = [...frame.colors.slice(0, hardware.state.keyLedCount), ...Array(Math.max(0,getCanvasCount(getLayoutModel()) - hardware.state.keyLedCount)).fill("#000000")];
      playback = {...playback,mode:"native",playing:false,lastError:null};
      return result;
    }
    case "audioInventory": audio.inventory(req); return {};
    case "audioPacket": return {accepted:audio.ingest(req)};
    case "screenPacket": return {accepted:audio.ingest(req)};
    case "audioStart": {
      // Screen-ambient capture is a Windows-shell capability; refusing it here
      // keeps a stale page from starting a source that cannot deliver frames.
      if(store.data.settings.audio.source==='screen' && process.platform!=="win32")
        throw new Error("屏幕取色需要 Windows 桌面版");
      if(!hardware.state.connected) throw new Error(store.data.settings.audio.source==='screen'?"屏幕取色需要 USB 有线连接":"声音律动需要 USB 有线连接");
      audio.start(store.data.settings.audio);
      try {
        await disableTrigger();
        game.status="idle";suspendedScene=null;pendingSceneRestore=false;
        await activate();
        playback={...playback,mode:"audio",playing:true};
        await muteGameSide();
        await output(blank());
      } catch(error) {audio.stop("lightingFailed");playback.mode="idle";playback.playing=false;integrationsSuspended=true;colors=blank();throw error;}
      return audio.snapshot(store.data.settings.audio);
    }
    case "audioStop": return playback.mode==="audio" ? stop() : audio.stop();
    case "refreshBluetooth":
      await refreshBluetooth(true);
      await syncKeyAdaptation(true);
      return bluetoothInput.snapshot();
    case "lightActivity":
      lightPower.activity();
      return lightPower.snapshot(store.data.settings);
    case "lightWake":
      lightPower.wake();
      codexLights.wake();
      return lightPower.snapshot(store.data.settings);
    case "checkFirmware":
      if (!hardware.state.connected && !hardware.state.firmwareDetectionAvailable) throw new Error("请先连接键盘，再检查固件。");
      void firmware.refresh(true);
      return firmware.snapshot(hardware.state);
    case "previewFunctionKeyRecovery": {
      if(keyCapture.active) throw new Error("请先结束快捷键录制，再检查和恢复按键。");
      if(!hardware.state.connected) throw new Error('请先连接需要恢复的键盘。');
      return hardware.request('previewFunctionKeyRecovery');
    }
    case "confirmFunctionKeyRecovery": {
      if(keyCapture.active || keyRecoveryInProgress) throw new Error("请先结束快捷键录制，再检查和恢复按键。");
      if (agentEnabled()) throw new Error(agentSource() === 'claude'
        ? '请先关闭 Claude Code 模式后再恢复按键。' : '请先关闭 Codex 模式后再恢复按键。');
      if(req.confirmSameKeyboard!==true) throw new Error('请先确认当前连接的是原来那一把键盘。');
      if(typeof req.token!=='string' || !req.token || req.token.length>200) throw new Error('恢复预览已失效，请重新检查。');
      keyRecoveryInProgress=true;
      try {
        await codexGestures.release();codexPresses.reset();
        const result=await hardware.request('confirmFunctionKeyRecovery',{token:req.token,sameKeyboard:true});
        await hardware.status();
        codexSetupRevision++;
        return result;
      } finally {keyRecoveryInProgress=false;}
      // A successful recovery leaves the keys restored. The next explicit
      // capture/mode command, never this confirmation, may lease them again.
    }
    case "prepareAppUpdate": {
      applicationUpdating = true;
      explicitDisconnect = true;
      resetAggregateObservation();
      try {
        await codexCommandBridge.close();
        audio.stop();
        await codexGestures.release();codexPresses.reset();
        await disableTrigger();
        await keyAdaptation.release('paused');
        playback.playing = false;
        // close() verifies durable deferred restoration when the USB cable is
        // absent, and otherwise restores the live keyboard before the shell exits.
        await hardware.close();
        invalidateLightingCache();
        return {ready:true};
      } catch(error) {applicationUpdating=false;codexCommandBridge.resume();throw error;}
    }
    case "resumeConnection":
      codexCommandBridge.resume();
      if(!explicitDisconnect && !driverHandoff) {
        connectionRecovery.reset();
        await reconcileHardwareError();
      }
      return {resumed:!explicitDisconnect && !driverHandoff};
    case "prepareFirmwareUpdate": {
      driverHandoff = true;
      explicitDisconnect = true;
      resetAggregateObservation();
      let releaseError;
      try { await keyAdaptation.release('paused'); } catch(error) { releaseError=error; }
      try { await stop(); } catch(error) { releaseError ??= error; }
      // Always release the USB handle, including after a failed restoration.
      // Durable journals remain intact, and a real owned failure still fails.
      try { await hardware.disconnect(); } catch(error) { releaseError ??= error; }
      if (releaseError || hardware.state.connected || hardware.state.recoveryPending || hardware.state.boardSleepLease?.pending ||
          (hardware.state.functionKeyRecoveryPending && !hasUnownedFunctionKeyHistory(hardware.state)) ||
          hardware.state.unsafeWritesNeeded || hardware.state.historicalRecoveryLost || hardware.state.error) {
        if(releaseError)console.error('NuPhyIO handoff:',releaseError.message);
        throw new Error("请关闭其他键盘设置程序，重新插拔键盘后再试。");
      }
      return { url: FIRMWARE_URL };
    }
    case "ambientLightSample": {
      const accepted=ambientLighting.receive(req.sample);
      return {accepted};
    }
    case "nativePermissions": {
      const previousHost=nativeHostPermissions;
      receiveNativePermissions(req.permissions);
      const changed=permissionKeys.some(key=>previousHost?.[key]!==nativeHostPermissions[key]);
      const previousHelper=hardware.state.permissions;
      // The host may not always get a focus/visibility event when the user
      // returns from the permission dialog. Keep the helper's independent
      // snapshot fresh when the native host reports a grant or while setup is
      // pending. A successful unchanged report does no extra work; a failed
      // check never reuses a previous grant.
      const helperPending=permissionKeys.some(key=>hardware.state.permissions?.[key]!==true);
      const refreshHelper=changed || (helperPending && Date.now()-nativeHelperPermissionsCheckedAt>=2000);
      let refreshError;
      if(refreshHelper) {
        nativeHelperPermissionsCheckedAt=Date.now();
        try {
          const latest=await hardware.request('permissions');
          if(!latest || permissionKeys.some(key=>typeof latest[key]!=='boolean')) throw new Error('暂时无法检查权限，请稍后重试。');
          hardware.state.permissions=latest;
        } catch(error) {
          // Never reuse a previous grant after a failed check. Retain the new
          // host snapshot so revocation takes effect even if the helper failed.
          hardware.state.permissions=Object.fromEntries(permissionKeys.map(key=>[key,null]));
          refreshError=error;
        }
      }
      const helperChanged=permissionKeys.some(key=>previousHelper?.[key]!==hardware.state.permissions?.[key]);
      if(changed || helperChanged) void codexCommandBridge.inspect();
      if((changed || helperChanged) && (agentEnabled() || keyCapture.active)) await syncKeyAdaptation(true);
      if(refreshError) throw refreshError;
      return {received:true};
    }
    case "openPermissionSettings": {
      if (!["inputMonitoring", "accessibility"].includes(req.permission))
        throw new Error("不支持这个权限设置");
      const result = await hardware.request("openPermissionSettings", {
        permission: req.permission,
      });
      hardware.state.permissions = result.permissions;
      return result;
    }
    case "refreshPermissions": {
      const previous=hardware.state.permissions;
      const previousHost=nativeHostPermissions;
      if(Object.hasOwn(req,'hostPermissions')) receiveNativePermissions(req.hostPermissions);
      let refreshError;
      try {
        const permissions=await hardware.request("permissions");
        if(!permissions || permissionKeys.some(key=>typeof permissions[key]!=='boolean')) throw new Error('暂时无法检查权限，请稍后重试。');
        hardware.state.permissions=permissions;
        nativeHelperPermissionsCheckedAt=Date.now();
      } catch(error) {
        hardware.state.permissions=Object.fromEntries(permissionKeys.map(key=>[key,null]));
        refreshError=error;
      }
      const changed=permissionKeys.some(key=>previous?.[key]!==hardware.state.permissions?.[key] || previousHost?.[key]!==nativeHostPermissions?.[key]);
      if(changed && (agentEnabled() || keyCapture.active)) await syncKeyAdaptation(true);
      if(refreshError)throw refreshError;
      return nativePermissions();
    }
    case "connect": {
      driverHandoff = false;
      explicitDisconnect = false;
      integrationsSuspended = false;
      // The current USB session is already verified and painting. A repeated
      // UI connect must not reopen its HID handle or consume the saved scene
      // before the temporary animation has handed it back.
      if (connectionWake.active && hardware.state.armed &&
          connectionWake.matches(connectionWake.current, hardware.state, hardware.transportEpoch))
        return hardware.state;
      connectionRecovery.begin();
      let result;
      try { result = await hardware.connect({connectionWake:connectionWake.available}); }
      catch(error) { observeConnectionFailure(error); throw error; }
      finally { connectionRecovery.finish(hardware.state); }
      await identifiedKeyboard();
      void firmware.refresh();
      invalidateLightingCache();
      if (hardware.state.capabilities?.perKey === false) return result;
      playback.lastError = null;
      if (!await beginConnectionWake({automatic:false})) await settleConnectedOutput({automatic:false});
      return result;
    }
    case "disconnect":
      explicitDisconnect = true;
      resetAggregateObservation();
      // Release USB even when restoring the original lighting fails. The
      // helper retains the journal and reports recovery separately.
      await stop({restore:false});
      await hardware.disconnect();
      return hardware.state;
    case "restore": {
      let modeError;
      if (agentEnabled() || store.data.settings.codexKeyAdaptation || store.data.settings.codexEnabled || store.data.settings.claudeEnabled) {
        try { await setAgentMode(agentSource(), false); } catch (error) { modeError=error; }
      }
      // If disabling failed before committing the intent, do not leave the
      // switch On while deliberately restoring stock colours underneath it.
      if (modeError && agentEnabled()) throw modeError;
      const result=await stop({resumeAgent:false,recoverCurrentProfile:true});
      if (modeError) throw modeError;
      return result;
    }
    case "stop":
      return stop();
    case "endEditorLighting":
      if(editorId && playback.editorId===editorId)delete playback.editorId;
      return {};
    case "pause":
      if (["idle", "agent"].includes(playback.mode)) return playback;
      if (["trigger","audio"].includes(playback.mode)) return stop();
      if (playback.mode === "game") {
        return pauseGame();
      }
      playback.playing = !playback.playing;
      if (playback.playing) {
        lightPower.wake();
        lightSleepStarted = null;
        await restoreGameSide();
        lastFrame = "";
        started = performance.now() - (playback.elapsed ?? 0);
        playback.mode = animation.effect === "static" ? "static" : "animation";
      } else {
        playback.elapsed = (lightSleepStarted ?? performance.now()) - started;
        playback.mode = "paused";
      }
      return playback;
    case "preview":
      audio.stop();
      baseColors = validateColors(req.colors);
      await disableTrigger();
      animation = { ...defaultAnimation };
      await restoreGameSide();
      game.status = "idle";
      suspendedScene = null;
      pendingSceneRestore = false;
      await activate();
      playback = { ...playback, mode: "static", playing: false, editorId };
      await output(baseColors);
      return playback;
    case "play":
      audio.stop();
      baseColors = validateColors(req.colors);
      animation = validateAnimation(req.animation);
      await disableTrigger();
      await restoreGameSide();
      suspendedScene = null;
      pendingSceneRestore = false;
      await activate();
      game.status = "idle";
      started = performance.now();
      playback = {
        ...playback,
        mode: animation.effect === "static" ? "static" : "animation",
        editorId,
        playing: true,
        elapsed: 0,
      };
      await output(renderAnimation(baseColors, animation, 0));
      return playback;
    case "saveScene":
      if(req.scene?.modelId !== undefined && req.scene.modelId !== getLayoutModel()) throw new Error("作品型号与当前键盘不一致，请先切换到对应键盘。");
      return { savedScene: await store.saveScene({ ...req.scene, modelId: getLayoutModel() }) };
    case "deleteScene":
      await store.deleteScene(req.id);
      return {};
    case "importScenes":
      return store.importScenes(req.scenes);
    case "settings": {
      if (req.settings && Object.hasOwn(req.settings,"sidebarFeatures") && Object.keys(req.settings).length!==1) throw new Error("请单独保存侧栏设置");
      if (req.settings && Object.hasOwn(req.settings,"sidebarFeatures")) {
        validateSettings(req.settings,store.data.settings);
        const previous=store.data.settings.sidebarFeatures;
        const removed=previous.filter(id=>!req.settings.sidebarFeatures.includes(id));
        let failure;
        try {await store.settings(req.settings);} catch(error) {failure=error;}
        // Apply cleanup only for a committed sidebar, including a partially
        // failed off-switch write. Unrelated additions leave output untouched.
        if (JSON.stringify(store.data.settings.sidebarFeatures)===JSON.stringify(req.settings.sidebarFeatures)) {
          if (removed.includes('codex')) {queueDisabledAgentOutput();syncAggregateObservation();keyBindingEpoch++;try{await codexGestures.release();}catch(error){failure??=error;}codexPresses.reset();}
          const ownsPlayback=removed.includes('game') && playback.mode==='game'
            || removed.includes('studio') && ['static','animation','paused','audio','trigger','native'].includes(playback.mode);
          if (removed.includes('studio')) {reconnectPlayback=null;suspendedScene=null;pendingSceneRestore=false;}
          if (ownsPlayback) {if(removed.includes('codex'))queueDisabledAgentOutput({whole:true});try{await stop();}catch(error){failure??=error;}}
          if (removed.includes('codex')) {
            try {await finishDisabledAgentOutput();}catch(error){failure??=error;}
            try {await syncKeyAdaptation();}catch(error){failure??=error;}
          }
        }
        if (failure) throw failure;
        return store.data.settings;
      }
      // Local visual preferences must not release held keys, rewrite RGB,
      // reset animation timing, or change hardware mappings.
      const visualKeys = ["airTopRightModule"];
      if (req.settings && typeof req.settings === "object" && !Array.isArray(req.settings) &&
          Object.keys(req.settings).length > 0 && Object.keys(req.settings).every(key => visualKeys.includes(key)))
        return store.settings(req.settings);
      // Reject an invalid mixed preference batch before touching held keys.
      validateSettings(req.settings, store.data.settings);
      const old = store.data.settings;
      const lightingKeys = ['brightness','ambientLighting','outputColorProfile','lightDurationMs','lightIdleMs','autoConnect','quotaSideEnabled','audio'];
      if (connectionWake.active && Object.entries(req.settings).some(([key,value]) =>
          (lightingKeys.includes(key) || key.startsWith('codex') || key.startsWith('claude') || key === 'agentSource') &&
          JSON.stringify(value) !== JSON.stringify(store.data.settings[key])))
        cancelConnectionWake('userAction');
      // Commit only disable intents before releasing held input. A failed
      // dictation stop must not keep mode/command keys enabled or enable a new
      // source. Remaining requested changes still wait for successful cleanup.
      const offKeys=['codexEnabled','claudeEnabled','codexCommandKeysEnabled','claudeCommandKeysEnabled','codexKeyAdaptation'];
      const offPatch=Object.fromEntries(offKeys.filter(key=>req.settings[key]===false && store.data.settings[key]!==false).map(key=>[key,false]));
      if(Object.keys(offPatch).length) {
        await store.settings(offPatch);keyBindingEpoch++;syncAggregateObservation();
        if ((old.agentSource==='claude'?old.claudeEnabled:old.codexEnabled) && !agentEnabled()) queueDisabledAgentOutput();
        let offError;
        try {await codexGestures.release();}catch(error){offError=error;}
        codexPresses.reset();
        try {await syncKeyAdaptation();}catch(error){offError??=error;}
        if(!agentEnabled()) {
          try {await finishDisabledAgentOutput();}catch(error){offError??=error;}
        }
        if(offError)throw offError;
      }
      await codexGestures.release();
      codexPresses.reset();
      if(audio.session && req.settings.audio && (req.settings.audio.source !== undefined && req.settings.audio.source!==old.audio.source || req.settings.audio.deviceId !== undefined && req.settings.audio.deviceId!==old.audio.deviceId)) await stop();
      const nextRequest={...req.settings};
      if (typeof req.settings.brightness === 'number') {
        const config=validateAmbientLighting(req.settings.ambientLighting??{},ambientSettings());
        nextRequest.ambientLighting=!lightPower.sleeping && !connectionWake.active
          ? ambientLighting.preference(config,hardware.state,old.brightness,req.settings.brightness) : config;
      }
      const releaseSide = agentSideReceipt && (req.settings.agentSource!==undefined || req.settings[`${agentSource()}LightZone`]!==undefined || req.settings[`${agentSource()}Enabled`]===false);
      // Persist Off and withdraw key ownership before any fallible restoration.
      // An unavailable keyboard must not turn a disabled feature back on.
      const settings = await store.settings(nextRequest);
      // Side mode cannot inherit an exclusive main-zone lease. Record its
      // return before key releases or the first restore can fail.
      const priorZoneSource=old.agentSource==='claude'?'claude':'codex';
      if (agentEnabled() && sideSelected() && (playback.mode==='agent' ||
          old[`${priorZoneSource}Enabled`] && agentLightZone(old,priorZoneSource,hardware.state.modelId)==='backlight')) queueDisabledAgentOutput();
      syncAggregateObservation();
      if (settings.ambientLighting.enabled !== old.ambientLighting?.enabled) ambientLighting.reset();
      if (typeof req.settings.brightness === 'number') ambientLighting.manualBrightness(settings.brightness);
      void codexCommandBridge.inspect();
      if(keyBindingFingerprint(old)!==keyBindingFingerprint(settings))keyBindingEpoch++;
      if(releaseSide) {
        let transitionError;
        try { await syncKeyAdaptation(); } catch(error) { transitionError=error; }
        try { await releaseAgentSide(); } catch(error) { transitionError??=error; }
        if(transitionError)throw transitionError;
      }
      hardware.setOutputColorProfile(settings.outputColorProfile);
      if (JSON.stringify(old.outputColorProfile) !== JSON.stringify(settings.outputColorProfile))
        invalidateLightingCache({preserveSide:true});
      codex.track?.([...(settings.slotIds ?? []),settings.codexWholeTaskId]);
      claude.track([...(settings.claudeSlotIds ?? []),settings.claudeWholeTaskId]);
      if (Object.keys(req.settings).some(key=>key.startsWith("codex") || key === "slotIds")) codexLights.wake();
      if (Object.keys(req.settings).some(key=>key.startsWith("claude") || key === "agentSource")) claudeLights.wake();
      // Switching integrations releases any key the other one was holding.
      if (req.settings.agentSource !== undefined && req.settings.agentSource !== old.agentSource) {
        await codexGestures.release();
        codexPresses.reset();
        codexSetupRevision++;
      }
      const previousAgentEnabled = old.agentSource === "claude" ? old.claudeEnabled : old.codexEnabled;
      const previousSource=old.agentSource === 'claude' ? 'claude' : 'codex';
      const oldWhole=previousAgentEnabled && agentLightZone(old,previousSource,hardware.state.modelId)==='backlight' && old[`${previousSource}LightMode`] === 'whole';
      const newWhole=agentEnabled() && !sideSelected() && settings[`${agentSource()}LightMode`] === 'whole';
      if (oldWhole && !newWhole && ['static','animation','paused'].includes(playback.mode)) await restoreGameSide();
      const startsAgentLighting = agentEnabled() && (!previousAgentEnabled || settings.agentSource !== old.agentSource || agentLightZone(old,previousSource,hardware.state.modelId)!==agentLightZone(settings,agentSource(),hardware.state.modelId)
        || req.settings[agentSource() === 'claude' ? 'claudeEnabled' : 'codexEnabled'] === true);
      // Starting task lighting is a new lighting session even when a previous
      // scene still owns the device. Do not inherit that scene's elapsed timer.
      // Colour/binding edits and repeated polls must not restart the timer.
      const keepsOrdinaryOutput=startsAgentLighting && ['static','animation','paused','audio'].includes(playback.mode);
      if (settings.lightDurationMs !== old.lightDurationMs || settings.lightIdleMs !== old.lightIdleMs || (startsAgentLighting && !keepsOrdinaryOutput)) lightPower.wake();
      if (
        old.quotaSideEnabled &&
        !settings.quotaSideEnabled &&
        !["game", "trigger", "audio", "agent"].includes(playback.mode) &&
        hardware.state.connected
      ) {
        await updateSide({ restore: true });
        lastQuotaColor = null;
      }
      if (settings.quotaSideEnabled !== old.quotaSideEnabled)
        quotaChanged = -Infinity;
      if (
        (settings.codexEnabled && !old.codexEnabled) ||
        (settings.claudeEnabled && !old.claudeEnabled) ||
        (settings.agentSource !== old.agentSource) ||
        (settings.quotaSideEnabled && !old.quotaSideEnabled)
      )
        integrationsSuspended = false;
      lastFrame = "";
      if (startsAgentLighting) await reconcileAgentLighting({resumeSuspended:true,replaceSpecialOutput:true});
      else if (!agentEnabled() && playback.mode === 'agent') await stop();
      else if (agentEnabled() && playback.mode === 'agent' && !integrationsSuspended && hardware.state.connected && !hardware.state.armed)
        await startAgentLighting();
      if (hardware.state.armed && ["static", "paused", "agent"].includes(playback.mode))
        await output(playback.mode === "paused" ? renderAnimation(baseColors, animation, playback.elapsed ?? 0) : baseColors);
      else if (hardware.state.armed && playback.mode === "game")
        await output(game.render());
      await syncKeyAdaptation();
      await syncAgentSide();
      void codexCommandBridge.inspect();
      return interfaceSettings(settings);
    }
    case "triggerArm": {
      await codexGestures.release();
      const pattern = validateColors(req.colors);
      const config = validateTrigger(req.trigger);
      if (config.effect==='cross' ? config.color==='#000000' : !layout.some(key => pattern[key.index] !== "#000000"))
        throw new Error("请先绘制图案，或选择默认爱心");
      if (!hardware.state.connected) throw new Error("请先连接键盘");
      audio.stop();
      await disableTrigger();
      game.status = "idle";
      suspendedScene = null;
      pendingSceneRestore = false;
      try {
        await activate();
        await muteGameSide();
        trigger.start(pattern, config);
        playback = { ...playback, mode: "trigger", playing: false, editorId };
        await output(blank());
        try {
          await hardware.request("triggerMonitor", {
            enabled: true,
            ...(config.effect==='cross'
              ? {mode:'typing',keyCodes:TYPING_KEYS.filter(key=>layout.some(position=>position.code===key.code)).map(key=>key.keyCode)}
              : {keyCode: TRIGGER_KEYS.find((key) => key.code === config.code).keyCode}),
          });
          triggerMonitor = "global";
        } catch (error) {
          if (error.code !== "INPUT_MONITORING_REQUIRED") throw error;
          triggerMonitor = "window";
          triggerWarning = process.platform === "win32"
            ? "Windows 拒绝了全局按键监听，当前仅在此窗口内触发。"
            : "macOS 未允许全局按键监听，当前仅在此窗口内触发。";
        }
      } catch (error) {
        await stop().catch(() => {});
        throw error;
      }
      return state().trigger;
    }
    case "triggerFire":
      if (!trigger.armed) throw new Error("请先启用按键触发");
      if(trigger.snapshot().config.effect==='cross'){
        const code=req.code==='F13'?'PrintScreen':req.code??'Space';
        if(!layout.some(key=>key.code===code))throw new Error('请选择支持的触发按键');
        return fireTrigger(code);
      }
      return fireTrigger();
    case "triggerKey": {
      const code=req.code==='F13'?'PrintScreen':req.code;
      if (triggerMonitor !== "window" || (trigger.snapshot().config.effect==='cross'
          ? !layout.some(key=>key.code===code)
          : code !== trigger.snapshot().config.code))
        return trigger.snapshot();
      return fireTrigger(code);
    }
    case "triggerStop":
      if (playback.mode === "trigger" || trigger.armed) return stop();
      return playback;
    case "gameSelect":
      validateGameType(req.gameType);
      if (["running", "paused"].includes(game.status))
        throw new Error("请先结束当前游戏");
      if (playback.mode === "game") await command({ op: "gameStop" });
      return game.select(req.gameType);
    case "gameRestart":
      // Repeated or queued Return presses must never restart a live round.
      if (playback.mode !== "game" || !["over", "won"].includes(game.status)) return game.snapshot();
      return command({ op: "gameStart", gameType: game.type, speed: req.speed ?? game.speed });
    case "gameStart":
      await codexGestures.release();
      validateGameType(req.gameType ?? game.type);
      if (
        !Number.isInteger(req.speed ?? 4) ||
        (req.speed ?? 4) < 1 ||
        (req.speed ?? 4) > 10
      )
        throw new Error("游戏速度应为 1–10");
      if (["trigger","audio"].includes(playback.mode)) await stop();
      if (playback.mode !== "game")
        suspendedScene = {
          integrationsSuspended,
          baseColors: [...baseColors],
          animation: { ...animation },
          playback: { ...playback },
          elapsed: playback.playing
            ? performance.now() - started
            : (playback.elapsed ?? 0),
        };
      await activate();
      await muteGameSide();
      game.start(req.speed ?? 4, req.gameType ?? game.type);
      pendingSceneRestore = false;
      playback = { ...playback, mode: "game", playing: true };
      lastGameTick = performance.now();
      await output(game.render());
      return game.snapshot();
    case "gameInput":
      if (req.pressed !== undefined && typeof req.pressed !== "boolean")
        throw new Error("游戏按键状态无效");
      if (req.code !== undefined && (typeof req.code !== "string" || req.code.length > 32))
        throw new Error("游戏按键无效");
      if (lightPower.sleeping && req.pressed !== false) return game.snapshot();
      game.input({ direction: req.direction, code: req.code, pressed: req.pressed ?? true });
      await persistGameScore();
      if (playback.mode === "game" && hardware.state.armed) {
        await output(game.render());
        if (["over", "won"].includes(game.status)) playback.playing = game.flashing;
      }
      return game.snapshot();
    case "gamePause":
      if (req.paused !== undefined && typeof req.paused !== "boolean")
        throw new Error("暂停状态无效");
      return pauseGame(req.paused);
    case "gameStop": {
      await restoreGameSide();
      game.status = "idle";
      if (suspendedScene) {
        const previous = suspendedScene;
        suspendedScene = null;
        baseColors = previous.baseColors;
        animation = previous.animation;
        playback = previous.playback;
        playback.elapsed = previous.elapsed;
        started = performance.now() - previous.elapsed;
        lastFrame = "";
        integrationsSuspended = previous.integrationsSuspended;
        if (playback.mode === "idle") await stop();
        else {
          pendingSceneRestore = true;
          await restorePendingScene();
        }
        integrationsSuspended = previous.integrationsSuspended;
        if (!integrationsSuspended) quotaChanged = -Infinity;
      } else await stop();
      return playback;
    }
    case "codexWake": // Older clients also wake the whole keyboard.
      lightPower.wake();
      return {...codexLights.snapshot(),sleeping:lightPower.sleeping};
    case "codexSelect": {
      if (!slots().some(task => task?.id === req.threadId)) throw new Error("任务不在当前六个槽位中");
      codexLights.select(req.threadId);
      wakeCodexInteraction();
      return codexLights.snapshot();
    }
    case "codexBind":
      return command({op:'settings',settings:rebindCodexKey(store.data.settings,req.group,req.index,req.code)});
    case "codexCapture": {
      if(keyRecoveryInProgress) throw new Error("正在恢复按键，请完成后再录制快捷键。");
      const wasActive=keyCapture.active;
      keyCapture.update(req.session,req.active);
      if (keyCapture.active && !wasActive) { await codexGestures.release(); codexPresses.reset(); }
      const adaptation=await syncKeyAdaptation();
      return {capturing:keyCapture.active,adaptation};
    }
    case "agentMode":
      return setAgentMode(req.source, req.enabled);
    case "codexAdapt": {
      await setAgentMode(req.source === 'claude' ? 'claude' : 'codex', true, {repairEmptyCustom:true});
      return syncKeyAdaptation(true);
    }
    case "codexAdaptRestore": {
      const result=await setAgentMode(agentSource(), false);
      return result.adaptation;
    }
    case "codexAdaptCheck":
      codexSetupRevision++;
      await refreshBluetooth(true);
      return syncKeyAdaptation(true);
    case "codexAdaptDriver":
      return command({op:'prepareFirmwareUpdate'});
    case "codexKeyStatus": {
      const allowed = new Set(agentBindings().map(key=>key.code));
      if (!Array.isArray(req.registered) || !Array.isArray(req.failed) || [...req.registered,...req.failed].some(code=>!allowed.has(code))) throw new Error('按键状态无效');
      codexKeyHost={registered:req.registered,failed:req.failed,suspended:req.suspended===true,updatedAt:Date.now()};
      await syncKeyAdaptation();
      return {received:true};
    }
    case "codexKey": {
      const gesture=physicalGesture(req);
      if(req.phase==='up') {
        const released=codexPresses.up(req.code,gesture?.id);
        traceKeyGesture(req,'release',{accepted:released});
        if(!released)return {ignored:true,reason:'stale-release'};
        return codexGestures.release(req.code);
      }
      if(req.phase!==undefined && req.phase!=='down') throw new Error('按键阶段无效');
      if(req.phase==='down'&&codexPresses.seen(req.code,gesture?.id)){
        traceKeyGesture(req,'ignored',{reason:'duplicate-press',targetId:req[capturedKeyContext]?.id??null});
        return {ignored:true,reason:'duplicate-press'};
      }
      const index=agentBindings().findIndex(key=>key.code===req.code);
      const captured=validateCapturedKey(req,index);
      if(index<0||!activeAgentBindings().some(binding=>binding.index===index))throw new Error('这个按键尚未绑定');
      if(req.phase==='down'&&!codexPresses.down(req.code,gesture?.id)){
        traceKeyGesture(req,'ignored',{reason:'duplicate-press',targetId:req[capturedKeyContext]?.id??null});
        return {ignored:true,reason:'duplicate-press'};
      }
      try {
        const context=Object.freeze({code:req.code,gestureId:gesture?.id??null,eventSource:gesture?.source??'legacy',
          ...(gesture?.time!==undefined?{eventTime:gesture.time}:{}),source:captured?.source??agentSource(),
          index,epoch:captured?.epoch??keyBindingEpoch,trustedNative:req[verifiedNativeGesture]===true,nativeEpoch:req.nativeKeyBindingEpoch});
        const result=await command({op:agentSource()==='claude'?'claudeSlot':'codexSlot',index,phase:req.phase,source:req.code,
          [capturedKeyContext]:captured,[taskOpenContext]:context});
        codexKeyEvent={id:++codexKeyEventId,code:req.code,ok:true,threadId:result?.threadId??null};
        traceKeyGesture(req,'completed',{targetId:result?.threadId??null});
        return result;
      } catch(error) {
        codexKeyEvent={id:++codexKeyEventId,code:req.code,ok:false,error:error.message,errorCode:error.code,
          ...(error.controlDiagnostic?{controlDiagnostic:error.controlDiagnostic}:{})};
        traceKeyGesture(req,'failed',{targetId:req[capturedKeyContext]?.id??null});
        throw error;
      }
    }
    case "codexSlot": {
      if (agentSource() !== "codex" || !codexKeysState().enabled || !Number.isInteger(req.index) || req.index < 0 || req.index > 11) throw new Error("命令键未启用");
      if(!activeAgentBindings().some(binding=>binding.index===req.index))throw new Error('此按键控制已关闭');
      const captured=validateCapturedKey(req,req.index);
      if (req.index < 6) {
        const threadId = captured ? captured.id : slots()[req.index]?.id;
        if (!threadId) throw new Error(store.data.settings.codexTaskSource==='custom'
          ? '自定义任务键尚未绑定，请在 Codex 页选择任务，或切换为「最近任务」。'
          : store.data.settings.codexTaskSource==='pinned' ? '暂无固定任务，请在 Codex 中固定任务，或切换为「最近任务」。'
          : '暂无可用任务，请先在 Codex 中打开一个聊天，再刷新状态。');
        return command({op:"codexAction",action:"task",threadId,[taskOpenContext]:req[taskOpenContext]});
      }
      return command({op:"codexAction",action:captured?captured.actionId:store.data.settings.codexCommandIds[req.index-6],phase:req.phase,source:req.source,[taskOpenContext]:req[taskOpenContext]});
    }
    case "readColors":
      return hardware.request("readColors");
    case "readBoardSleep":
      return hardware.request("readBoardSleep");
    case "verifyColors": {
      if (!hardware.state.connected || !hardware.state.armed) throw new Error("请先连接键盘并播放灯效");
      // HTTP commands and tick both own `busy` until their awaited output has
      // completed. Capture here, after any in-flight tick, before queuing read.
      const committed = lastCommittedWire;
      if (!committed || committed.session !== hardware.state.connectionSessionId ||
          committed.epoch !== hardware.transportEpoch || committed.modelId !== getLayoutModel())
        throw new Error("当前灯效尚未提交，请重新播放后再校验");
      const actual = await hardware.request("readColors");
      if (!hardware.state.connected || !hardware.state.armed ||
          committed.session !== hardware.state.connectionSessionId || committed.epoch !== hardware.transportEpoch ||
          committed.modelId !== getLayoutModel()) throw new Error("键盘连接已改变，请重新播放后再校验");
      const count = committed.count;
      const expected = committed.colors.slice(0, count).map((color,index) => actual.customColorScale === 200
        ? '#'+[1,3,5].map((start,channel)=>{
            let value=Math.floor(parseInt(color.slice(start,start+2),16)*200/255);
            if(getLayoutModel()==="air75-v3"&&index===83&&channel>0)value=Math.floor(value*150/255);
            return value.toString(16).padStart(2,'0');
          }).join('') : color);
      const mismatches = expected.flatMap((color,index) => color.toLowerCase() === actual.colors?.[index]?.toLowerCase() ? [] : [index]);
      return {matches:mismatches.length === 0,checked:count,mismatches,expected,actual:actual.colors?.slice(0,count)};
    }
    case "refreshCodex":
      return codex.refresh();
    case "codexAction": {
      if(req.phase==='up') return codexGestures.release(req.source??'button');
      const action = codex.action(
        req.action === "task" ? "openTask" : req.action,
        { threadId: req.threadId },
      );
      if (!action.available&&!action.requiresDedicatedShortcut)
        throw new Error(action.reason ?? "这个快捷操作暂不可用");
      if(action.requiresPhysicalPress) {
        const press=req[taskOpenContext];
        if(req.phase!=='down'||!press?.gestureId||press.trustedNative!==true||press.nativeEpoch!==keyBindingEpoch||press.source!=='codex')
          throw new Error('此操作仅由实体命令键触发；请在 Codex 中确认当前请求或输入。');
      }
      if (action.type === "deepLink") {
        await codexGestures.release();
        const threadId = decodeURIComponent(new URL(action.url).pathname.slice(1));
        const delivery=beginTaskOpen(req,threadId);
        let result;
        try {
          result=await hardware.request("shortcut", {action:"task",threadId,diagnosticId:delivery.diagnosticId});
          finishTaskOpen(delivery);
        } catch(error) {
          finishTaskOpen(delivery,error);
          throw error;
        }
        codexLights.select(threadId);
        wakeCodexInteraction();
        return {...result,threadId};
      }
      if (action.requiresVerifiedApprovalContext&&!action.requiresDedicatedShortcut)
        throw new Error(
          "请在 Codex 的当前审批卡中批准或拒绝；此处无法确认审批上下文",
        );
      const press=req[taskOpenContext];
      const binding=action.id==='dictation'&&press?.trustedNative===true?codexBindings(store.data.settings).find(key=>key.code===press.code):null;
      const physicalHold=binding?{gestureId:press.gestureId,sourceKeyCode:binding.keyCode,bindingEpoch:press.nativeEpoch}:undefined;
      const result = await codexGestures.execute(action,{phase:req.phase,source:req.source,physicalHold});
      wakeCodexInteraction();
      return result;
    }
    case "refreshClaude":
      return claude.refresh();
    case "claudeHookStatus":
      return claude.hookStatus();
    case "claudeHookInstall": {
      // process.execPath is preferred; the packaged runtime and common install
// locations are kept as fallbacks in case this bundle is moved later.
      const result = await claude.install({ nodeCandidates: [process.execPath, path.join(root, "runtime/node")] });
      await syncKeyAdaptation();
      return result;
    }
    case "claudeHookRemove":
      return claude.remove({ purgeSpool: req.purgeSpool !== false });
    case "claudeWake":
      lightPower.wake();
      claudeLights.wake();
      return {...claudeLights.snapshot(),sleeping:lightPower.sleeping};
    case "claudeSelect": {
      if (!claudeSlots().some(task => task?.id === req.sessionId)) throw new Error("这个会话不在当前六个灯位中");
      claudeLights.select(req.sessionId);
      return claudeLights.snapshot();
    }
    case "claudeBind":
      return command({op:'settings',settings:rebindClaudeKey(store.data.settings,req.group,req.index,req.code)});
    case "claudeSlot": {
      if (agentSource() !== "claude" || !codexKeysState().enabled || !Number.isInteger(req.index) || req.index < 0 || req.index > 11)
        throw new Error("命令键未启用");
      if(!activeAgentBindings().some(binding=>binding.index===req.index))throw new Error('此按键控制已关闭');
      const captured=validateCapturedKey(req,req.index);
      claudeLights.wake();
      if (req.index < 6) {
        const sessionId=captured?captured.id:claudeSlots()[req.index]?.id;
        if (!sessionId) throw new Error("这个任务键尚未绑定会话");
        return command({op:"claudeAction",action:"task",sessionId});
      }
      return command({op:"claudeAction",action:captured?captured.actionId:store.data.settings.claudeCommandIds[req.index-6],
        ...(captured?{sessionId:captured.id,[capturedKeyContext]:captured}:{})});
    }
    case "claudeAction": {
      if (req.phase === 'up') return {released:false};
      const tasks = claudeTasks();
      const session = req.sessionId ? tasks.find(task => task.id === req.sessionId) ?? null : null;
      if (req.sessionId && !session) throw new Error("这个会话已不在当前列表中");
      if (req.action === "task") {
        if (!session) throw new Error("这个任务键尚未绑定会话");
        claudeLights.select(session.id);
        const choice = store.data.settings.claudeTaskAction ?? "focusApp";
        if (choice === "selectOnly") return {selected:session.id};
        const descriptor = claude.action(choice, {session});
        if (!descriptor.available) throw new Error(descriptor.reason ?? "这个操作暂不可用");
        return {...await claude.execute(descriptor), selected:session.id};
      }
      const descriptor = claude.action(req.action, {session: req[capturedKeyContext]?session:session ?? claudeSelected() ?? claudeSlots().find(Boolean) ?? null});
      if (!descriptor.available) throw new Error(descriptor.reason ?? "这个操作暂不可用");
      if (descriptor.type === "local") return claudeLocalCommand(req.action);
      claudeLights.wake();
      return claude.execute(descriptor);
    }
    default:
      throw new Error("不支持的操作");
  }
}
/** Commands NuPhyLab can answer on its own; none of them reach Claude Code. */
async function claudeLocalCommand(id) {
  const available = claudeSlots().filter(Boolean);
  switch (id) {
    case "none":
      return {handled:true};
    case "refresh":
      return claude.refresh();
    case "wakeLights":
      lightPower.wake();
      claudeLights.wake();
      return lightPower.snapshot(store.data.settings);
    case "toggleLightMode":
      return command({op:"settings",settings:{claudeLightMode:store.data.settings.claudeLightMode==="whole"?"keys":"whole"}});
    case "nextTask":
    case "prevTask": {
      if (!available.length) throw new Error("当前没有可切换的会话");
      const index = available.findIndex(task => task.id === claudeLights.selectedId);
      const target = index < 0 ? 0 : index + (id === "nextTask" ? 1 : -1);
      const next = available[((target % available.length) + available.length) % available.length];
      claudeLights.select(next.id);
      return {selected:next.id};
    }
    case "nextAttention": {
      const ranked=[...available].sort((a,b)=>(CLAUDE_ATTENTION_RANK[a.status] ?? 6)-(CLAUDE_ATTENTION_RANK[b.status] ?? 6));
      const target=ranked.find(task=>["awaitingApproval","error","awaitingInput"].includes(task.status));
      if (!target) throw new Error("当前没有需要关注的会话");
      claudeLights.select(target.id);
      return {selected:target.id};
    }
    default:
      throw new Error("这个操作暂不可用");
  }
}
hardware.on("shortcut", (event) => {
  if (!agentEnabled()||sideSelected()) return;
  const capturedEpoch=keyBindingEpoch;
  if (agentSource() === "claude") {
    const session = event.action === "slot" ? claudeSlots()[event.index] : null;
    if (session)
      serialized(() => capturedEpoch===keyBindingEpoch && agentEnabled() && !sideSelected() ? command({ op: "claudeAction", action: "task", sessionId: session.id }) : undefined).catch((e) => {
        playback.lastError = e.message;
      });
    return;
  }
  const task = event.action === "slot" ? slots()[event.index] : null;
  if (task)
    serialized(() =>
      capturedEpoch===keyBindingEpoch && agentEnabled() && !sideSelected() ? command({ op: "codexAction", action: "task", threadId: task.id }) : undefined,
    ).catch((e) => {
      playback.lastError = e.message;
    });
});
hardware.on("triggerKey", (event) => {
  const generation = triggerGeneration;
  const cross=trigger.snapshot().config.effect==='cross';
  if (triggerMonitor !== "global" || !trigger.armed || !cross&&trigger.flashing) return;
  if(cross){
    const key=TYPING_KEYS.find(key=>key.keyCode===event.keyCode&&layout.some(position=>position.code===key.code));
    if(!key)return;
    const at=performance.now();
    serialized(()=>generation===triggerGeneration?fireTrigger(key.code,at):undefined)
      .catch(error=>{playback.lastError=error.message;});
    return;
  }
  const selected = TRIGGER_KEYS.find((key) => key.code === trigger.snapshot().config.code);
  if (event.keyCode !== selected?.keyCode) return;
  serialized(() => generation === triggerGeneration ? fireTrigger() : undefined)
    .catch((error) => { playback.lastError = error.message; });
});
const uiDir = process.env.AIR_STUDIO_UI ?? path.join(root, "ui/dist");
const mime = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".json": "application/json; charset=utf-8",
  ".ico": "image/x-icon",
  ".mp3": "audio/mpeg",
  ".wav": "audio/wav",
};
function json(res, status, obj) {
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
  });
  res.end(JSON.stringify(obj));
}
const server = http.createServer(async (req, res) => {
  res.setHeader("X-Content-Type-Options", "nosniff");
  res.setHeader("X-Frame-Options", "DENY");
  res.setHeader("Referrer-Policy", "no-referrer");
  const expected = `127.0.0.1:${server.address()?.port}`;
  if (req.headers.host !== expected) {
    json(res, 403, { ok: false, error: "仅允许本机访问" });
    return;
  }
  let url;
  try {
    url = new URL(req.url, `http://${expected}`);
  } catch {
    json(res, 400, { ok: false, error: "地址无效" });
    return;
  }
  if (url.pathname.startsWith("/api/")) {
    if (stopping) {
      json(res, 503, { ok: false, error: "软件正在恢复键盘并退出" });
      return;
    }
    if (
      req.headers["x-air-token"] !== token ||
      (req.headers.origin && req.headers.origin !== `http://${expected}`)
    ) {
      json(res, 403, { ok: false, error: "本机连接已过期，请重新打开窗口" });
      return;
    }
    try {
      if(url.pathname.startsWith('/api/music/')){const result=await musicRoutes.handle(req,url);return json(res,result.status,result.body);}
      if (req.method === "GET" && url.pathname === "/api/state")
        return json(res, 200, state());
      if (req.method === "GET" && url.pathname === "/api/layout")
        return json(res, 200, layout);
      if (req.method === "POST" && url.pathname === "/api/command") {
        let body = "";
        for await (const chunk of req) {
          body += chunk;
          if (body.length > 8 * 1024 * 1024) {
            json(res, 413, { ok: false, error: "文件过大，最大 8 MB" });
            return;
          }
        }
        let value;
        try {
          value = JSON.parse(body);
        } catch {
          throw new Error("数据不是有效的 JSON");
        }
        if(value?.op==='settings'&&value.settings&&Object.hasOwn(value.settings,'sidebarFeatures')&&Object.keys(value.settings).length!==1)throw new Error("请单独保存侧栏设置");
        if(value?.op==='codexKey'&&verifyNativeKey(value))value[verifiedNativeGesture]=true;
        const captured = captureTaskRequest(value);
        const result = await serialized(() => command(captured));
        return json(res, 200, { ok: true, result });
      }
      if (req.method === "POST" && url.pathname === "/api/typing") {
        // Typing Sounds bridge: the shell forwards every
        // window.webkit.messageHandlers.typingSounds.postMessage call here and
        // returns `result` (the TypingStatus object) to the page.
        let body = "";
        for await (const chunk of req) {
          body += chunk;
          if (body.length > 1024 * 1024) {
            json(res, 413, { ok: false, error: "请求过大" });
            return;
          }
        }
        let value;
        try {
          value = JSON.parse(body);
        } catch {
          throw new Error("数据不是有效的 JSON");
        }
        const typingOps = { status: "typingStatus", save: "typingSave", preview: "typingPreview", stopPreview: "typingStopPreview" };
        const typingOp = typingOps[value?.op];
        if (!typingOp) throw new Error("未知的模拟声浪操作");
        const args = typingOp === "typingSave" ? { patch: value.patch }
          : typingOp === "typingPreview" ? { pack: value.pack, ...(value.group !== undefined ? { group: value.group } : {}) }
          : {};
        const result = await hardware.request(typingOp, args);
        // Arm the pause coordinator with the freshest preferences.
        if (typingOp === "typingStatus" || typingOp === "typingSave") {
          typingCoordination.known = true;
          typingCoordination.enabled = result?.preferences?.enabled === true;
          typingCoordination.reason = null;
        }
        return json(res, 200, { ok: true, result });
      }
      if (req.method === "POST" && url.pathname === "/api/selection") {
        // Smart Selection bridge: the shell forwards every
        // window.webkit.messageHandlers.selectionLab.postMessage call here.
        // save/models/test/deleteKey/status answer a JSON result; stream pipes
        // normalized SSE deltas straight through.
        let body = "";
        for await (const chunk of req) {
          body += chunk;
          if (body.length > 16 * 1024 * 1024) {
            json(res, 413, { ok: false, error: "请求过大" });
            return;
          }
        }
        let value;
        try {
          value = JSON.parse(body);
        } catch {
          throw new Error("数据不是有效的 JSON");
        }
        if (value?.op === "stream") {
          await selectionAI.stream(value, res);
          return;
        }
        const result = await selectionAI.handle(value?.op, value);
        return json(res, 200, { ok: true, result });
      }
      return json(res, 404, { ok: false, error: "接口不存在" });
    } catch (e) {
      // The shell maps e.code onto the UI's issue labels (settings/audio/…);
      // /api/command callers only read the message.
      return json(res, 400, { ok: false, error: e.message, ...(e.code !== undefined ? { code: e.code } : {}) });
    }
  }
  if (req.method !== "GET") {
    res.writeHead(405);
    res.end();
    return;
  }
  try {
    const requested = decodeURIComponent(url.pathname);
    if (requested.includes("\0")) throw new Error("invalid path");
    let filename = path.resolve(uiDir, "." + requested);
    if (
      !filename.startsWith(path.resolve(uiDir) + path.sep) &&
      filename !== path.resolve(uiDir)
    )
      throw new Error("invalid path");
    if (requested === "/" || !path.extname(filename))
      filename = path.join(uiDir, "index.html");
    let body = await readFile(filename);
    if (path.extname(filename) === ".html") {
      body = body
        .toString()
        .replace('<html>', `<html lang="${interfaceSettings(store.data.settings).language}">`)
        .replace(
          "<head>",
          `<head><script>window.__AIR_TOKEN__=${JSON.stringify(token)}</script>`,
        );
      res.setHeader(
        "Content-Security-Policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'none'",
      );
    }
    res.writeHead(200, {
      "Content-Type":
        mime[path.extname(filename)] ?? "application/octet-stream",
      "Cache-Control": "no-store",
    });
    res.end(body);
  } catch {
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("NuPhyLab 界面尚未构建。请运行 npm run build。");
  }
});
server.once("error", error => {
  if (error.code === "EADDRINUSE" && !process.env.AIR_STUDIO_PORT && process.env.AIR_STUDIO_PREFERRED_PORT) server.listen(0, "127.0.0.1");
  else { console.error(error.message); process.exitCode = 1; void shutdown(); }
});
server.once("listening", async () => {
  const address = server.address();
  const info = {
    port: address.port,
    url: `http://127.0.0.1:${address.port}`,
    pid: process.pid,
    token,
  };
  // Atomic write (tmp + rename) so a crash mid-write can never leave a
  // truncated runtime.json holding the session token.
  const runtimeFile = path.join(dataDir, "runtime.json");
  const runtimeTmp = `${runtimeFile}.${process.pid}.tmp`;
  await writeFile(runtimeTmp, JSON.stringify(info), { mode: 0o600 });
  await rename(runtimeTmp, runtimeFile);
  console.log(
    JSON.stringify({ event: "ready", port: address.port, url: info.url }),
  );
  syncAggregateObservation();
  codex.start().catch((e) => {
    playback.lastError = "Codex 读取暂不可用：" + e.message;
  });
  claude.start().catch((e) => {
    playback.lastError = "Claude Code 读取暂不可用：" + e.message;
  });
});
server.listen(port, "127.0.0.1");
hardware.on("diagnostic", detail => process.stderr.write(`[HIDBridge] ${detail}`));
async function shutdown() {
  const commandBridgeClosed=codexCommandBridge.close();
  if (stopping) return;
  stopping = true;
  cancelConnectionWake('shutdown');
  audio.stop();
  playback.playing = false;
  timer.stop();
  firmware.close();
  server.close();
  let exitCode = process.exitCode || 0;
  try {
    while (busy) await new Promise((r) => setTimeout(r, 20));
    await commandTail;
    await musicRoutes.drain();
    await commandBridgeClosed;
    // A failure in one cleanup step must not skip keyboard restoration or
    // leave another child process running after the application has exited.
    for (const [stage, cleanup] of [
      ["trigger", () => disableTrigger()],
      ["held shortcuts", () => codexGestures.release()],
      ["keyboard", () => hardware.close()],
      ["Codex connection", () => codex.stop()],
      ["Claude Code connection", () => claude.stop()],
    ]) {
      try { await cleanup(); }
      catch(error) {console.error(`Shutdown ${stage}: ${error.protocolDetail ?? error.message}`);exitCode=1;}
    }
  } catch (e) {
    console.error(e.message);
    exitCode = 1;
  } finally {
    server.close();
    process.exit(exitCode);
  }
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
// Windows cannot deliver SIGTERM: a host requests a graceful stop by sending
// CTRL_BREAK or closing this stdin pipe. Closing stdin is indistinguishable
// from a process launched with no stdin at all, so the pipe watch is opt-in
// via AIR_STUDIO_STDIN_EXIT — the host that holds stdin open sets it.
if (process.platform === "win32") {
  process.on("SIGBREAK", shutdown);
  if (process.env.AIR_STUDIO_STDIN_EXIT && !process.stdin.isTTY) {
    // 'end' fires only once the stream is consumed: start reading stdin.
    process.stdin.resume();
    process.stdin.on("end", shutdown);
    process.stdin.on("close", shutdown);
  }
}
// The Rust shell can die without SIGTERM (hard kill). Stop holding USB,
// shortcuts and lighting once the recorded parent is no longer our parent.
watchNativeParent({parentPid:process.env.AIR_STUDIO_PARENT_PID, onLost:() => { void shutdown(); }});
