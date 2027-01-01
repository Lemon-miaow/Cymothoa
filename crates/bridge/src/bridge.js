(function (realExports, sockPath) {
  const net = process.getBuiltinModule('node:net');
  const fs = process.getBuiltinModule('node:fs');
  const path = process.getBuiltinModule('node:path');
  const crypto = process.getBuiltinModule('node:crypto');
  const https = process.getBuiltinModule('node:https');
  const { Buffer } = process.getBuiltinModule('node:buffer');

  const INITIAL_BACKOFF_MS = 500;
  const MAX_BACKOFF_MS = 5000;
  const SEND_WAIT_MS = 15000;
  const FORWARD_LANE_WAIT_MS = 5000;
  const MEDIA_WAIT_MS = 30000;
  const GROUP_FILE_WAIT_MS = 120000;
  const GROUP_LIST_WAIT_MS = 5000;
  const MAX_RECV_BUF_BYTES = 4 * 1024 * 1024;
  const PUSH_WAIT_MS = 8000;
  const OCR_WAIT_MS = 10000;
  const PTLOGIN_JUMP = 'https://ssl.ptlogin2.qq.com/jump';
  const MAX_JUMP_HOPS = 5;
  const JUMP_BUDGET_MS = 12000;
  const MAX_TRACKED_PUSHES = 512;
  const RENAME_NEEDS_MEMBER_MODE = 1287;
  const GroupListUpdate = { REFRESH_ALL: 0, GET_ALL: 1, MODIFIED: 2, REMOVE: 3 };

  let session = null;
  let loginService = null;
  let msgService = null;
  let groupService = null;
  let sessionReady = false;
  let socket = null;
  let recvBuf = '';
  let backoffMs = INITIAL_BACKOFF_MS;
  let cachedGroups = [];
  let groupListSeen = false;
  const loginState = {
    connected: false,
    // Set by a sign-in, a scan, or a quick-login call, and kept until the host process exits.
    tried: false,
    qrUrl: null,
    scanned: false,
    uin: null,
    uid: null,
    nick: '',
    lastError: null,
  };
  const presence = { linkLost: false, online: null, status: null };
  const sessionProxies = new WeakMap();
  const loginServiceProxies = new WeakMap();
  const msgServiceProxies = new WeakMap();
  const groupServiceProxies = new WeakMap();
  const buddyServiceProxies = new WeakMap();
  const profileServiceProxies = new WeakMap();
  let buddyService = null;
  let profileService = null;
  const sendWaiters = [];
  const forwardWaiters = [];
  const groupListWaiters = [];
  const groupDetailWaiters = [];
  const shutListWaiters = [];
  const sysNotifyWaiters = [];
  const bulletinWaiters = [];
  const groupFileWaiters = [];
  const userDetailWaiters = [];
  const ocrWaiters = [];
  const onlineDevWaiters = [];
  const doubtBuddyWaiters = [];
  const mediaWaiters = new Map();
  const firstPushes = new Map();
  const lanes = new Map();
  let lastWaitId = 0;

  function safeStringify(value) {
    return JSON.stringify(value, function (key, v) {
      const raw = this && typeof this === 'object' ? this[key] : v;
      if (typeof raw === 'bigint') return raw.toString();
      if (raw instanceof Map) return Object.fromEntries(raw);
      if (Buffer.isBuffer(raw) || raw instanceof Uint8Array) return Buffer.from(raw).toString('base64');
      return v;
    });
  }

  function sendFrame(frame) {
    if (!socket || socket.destroyed) return;
    try {
      let line = safeStringify(frame);
      // The engine skips an oversized line, so the waiting call gets a short error reply instead.
      if (Buffer.byteLength(line, 'utf8') > MAX_RECV_BUF_BYTES) {
        if (frame.kind !== 'reply') return;
        line = safeStringify({
          kind: 'reply',
          id: frame.id,
          reply: { status: 'err', message: 'reply exceeds the bridge frame limit' },
        });
      }
      socket.write(line + '\n');
    } catch {}
  }

  function sendEvent(event) {
    sendFrame({ kind: 'event', ...event });
  }

  function toNtPeer(peer) {
    const map = { c2c: 1, group: 2, temp: 100 };
    return {
      chatType: map[peer?.chat_type] ?? 1,
      peerUid: String(peer?.peer_uid ?? ''),
      guildId: String(peer?.guild_id ?? ''),
    };
  }

  function nativeProxy(target, getHook, constructHook) {
    const facade = typeof target === 'function' ? function () {}.bind(null) : {};
    const proxy = new Proxy(facade, {
      get: (_, key) => getHook(key),
      has: (_, key) => Reflect.has(target, key),
      ownKeys: () => Reflect.ownKeys(target),
      getOwnPropertyDescriptor: (_, key) => {
        const desc = Reflect.getOwnPropertyDescriptor(target, key);
        return desc ? { ...desc, configurable: true } : undefined;
      },
      getPrototypeOf: () => Reflect.getPrototypeOf(target),
      set: (_, key, value) => Reflect.set(target, key, value, target),
      apply: (_, thisArg, args) => Reflect.apply(target, thisArg, args),
      construct: (_, args, newTarget) => {
        const inst = Reflect.construct(target, args, newTarget === proxy ? target : newTarget);
        return constructHook ? constructHook(inst) : inst;
      },
    });
    return proxy;
  }

  // Taps only follow callbacks the host listener already has, so its set of methods stays the same.
  function wrapListenerObject(listener, hooks, taps = {}) {
    const target = listener && typeof listener === 'object' ? listener : {};
    const methods = new Map();
    const descriptors = Object.getOwnPropertyDescriptors(target);
    const wrapped = {};
    const wrap = (name, hook) => (...args) => {
      const orig = target[name];
      const ret = typeof orig === 'function' ? Reflect.apply(orig, target, args) : undefined;
      try {
        hook(...args);
      } catch {}
      return ret;
    };

    for (const [name, hook] of Object.entries(hooks)) {
      wrapped[name] = wrap(name, hook);
      descriptors[name] = { value: wrapped[name], enumerable: true, configurable: true };
    }
    for (const [name, tap] of Object.entries(taps)) {
      if (typeof target[name] === 'function') wrapped[name] = wrap(name, tap);
    }

    const holder = Object.create(Object.getPrototypeOf(target), descriptors);
    return nativeProxy(holder, (key) => {
      if (Object.prototype.hasOwnProperty.call(wrapped, key)) return wrapped[key];
      const val = Reflect.get(target, key, target);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!methods.has(val)) methods.set(val, val.bind(target));
      return methods.get(val);
    });
  }

  function removeWaiter(list, entry) {
    const idx = list.indexOf(entry);
    if (idx >= 0) list.splice(idx, 1);
    if (entry.timer) clearTimeout(entry.timer);
  }

  function isMultiForwardArk(msg) {
    const els = Array.isArray(msg?.elements) ? msg.elements : [];
    for (const el of els) {
      if (el?.elementType === 16 && el?.multiForwardMsgElement?.resId) return true;
      const bytes = el?.arkElement?.bytesData;
      if (typeof bytes === 'string' && bytes.includes('com.tencent.multimsg')) return true;
    }
    return false;
  }

  function waiterForPeer(msg) {
    const peerUid = String(msg.peerUid ?? '');
    const forward = isMultiForwardArk(msg) ? forwardWaiters.find((w) => w.peerUid === peerUid) : undefined;
    return forward ?? sendWaiters.find((w) => !w.uniqueId && w.peerUid === peerUid);
  }

  function newestWaitAtFirstPush(msgId) {
    if (!firstPushes.has(msgId)) {
      firstPushes.set(msgId, lastWaitId);
      if (firstPushes.size > MAX_TRACKED_PUSHES) firstPushes.delete(firstPushes.keys().next().value);
    }
    return firstPushes.get(msgId);
  }

  function notifySendWaiters(msg) {
    const msgId = String(msg.msgId ?? '');
    const uniqueId = String(msg.guildId ?? '');
    const status = Number(msg.sendStatus ?? -1);
    const byId = sendWaiters.find((w) => w.uniqueId && w.uniqueId === uniqueId);
    const fromSelf = !loginState.uid || String(msg.senderUid ?? '') === loginState.uid;
    if (!byId && !fromSelf) return;

    const firstPush = newestWaitAtFirstPush(msgId);
    const waiter = byId ?? waiterForPeer(msg);
    if (!waiter) return;
    // The host pushes old messages again when they change, and those must not confirm a newer send.
    if (!byId && firstPush < waiter.id) return;
    const list = sendWaiters.includes(waiter) ? sendWaiters : forwardWaiters;
    if (status === 2) {
      removeWaiter(list, waiter);
      waiter.resolve({ msgId, sendStatus: status, raw: msg });
    } else if (status === 0 && list === sendWaiters) {
      removeWaiter(list, waiter);
      waiter.reject(new Error(`send failed with sendStatus=${status}`));
    }
  }

  function removeMediaWaiter(key, entry) {
    const list = mediaWaiters.get(key);
    if (!list) return;
    const idx = list.indexOf(entry);
    if (idx >= 0) list.splice(idx, 1);
    if (list.length === 0) mediaWaiters.delete(key);
    if (entry.timer) clearTimeout(entry.timer);
  }

  function resolveMediaWaiters(key, info) {
    const list = mediaWaiters.get(key);
    if (!list) return;
    mediaWaiters.delete(key);
    for (const waiter of list) {
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.resolve(info);
    }
  }

  function notifyMediaWaiters(info) {
    resolveMediaWaiters(`${info.msgId ?? ''}:${info.msgElementId ?? info.elementId ?? ''}`, info);
    resolveMediaWaiters(`model:${info.commonFileInfo?.fileModelId ?? ''}`, info);
  }

  function forgetPresence() {
    presence.linkLost = false;
    presence.online = null;
    presence.status = null;
  }

  function endLogin(tips) {
    sessionReady = false;
    loginState.uin = null;
    loginState.uid = null;
    loginState.nick = '';
    forgetPresence();
    sendEvent({ event: 'kicked_offline', tips });
  }

  function noteOnline(online) {
    if (typeof online !== 'boolean') return;
    presence.online = online;
    sendEvent({ event: 'online_status', online });
  }

  function noteSelfStatus(info) {
    const status = Number(info?.status);
    const foreign = info?.uid && loginState.uid && String(info.uid) !== loginState.uid;
    if (foreign || !Number.isInteger(status)) return;
    presence.status = status;
    sendEvent({ event: 'self_status', status });
  }

  function wrapMsgListener(listener) {
    const hooks = {
      onRecvMsg: (msgList) => {
        const items = Array.isArray(msgList) ? msgList : [msgList];
        for (const raw of items) {
          if (raw) sendEvent({ event: 'recv_msg', raw });
        }
      },
      onMsgInfoListUpdate: (msgList) => {
        const items = Array.isArray(msgList) ? msgList : [msgList];
        for (const raw of items) {
          if (!raw) continue;
          notifySendWaiters(raw);
          sendEvent({ event: 'msg_update', raw });
        }
      },
      onMsgRecall: (chatType, peerUid, msgId) => {
        if (msgId == null) return;
        sendEvent({ event: 'msg_recall', raw: { chatType, peerUid: String(peerUid ?? ''), msgId: String(msgId) } });
      },
      onRichMediaDownloadComplete: (info) => {
        if (!info) return;
        notifyMediaWaiters(info);
        sendEvent({ event: 'rich_media_complete', raw: info });
      },
      onRecvSysMsg: (buf) => {
        if (buf) sendEvent({ event: 'sys_msg', raw: buf });
      },
      onGroupFileInfoAdd: (info) => {
        if (info) sendEvent({ event: 'group_file_upload', raw: info });
      },
      onGroupFileInfoUpdate: (info) => {
        if (!info) return;
        resolveMatchingWaiter(groupFileWaiters, (w) => !w.reqId || String(info.reqId ?? '') === w.reqId, info);
      },
      onQQScreenOCRComplete: (info) => {
        if (!info) return;
        resolveMatchingWaiter(ocrWaiters, () => true, info);
      },
      onLineDev: (devs) => {
        const list = Array.isArray(devs) ? devs : [];
        while (onlineDevWaiters.length > 0) {
          const w = onlineDevWaiters.shift();
          if (w.timer) clearTimeout(w.timer);
          w.resolve(list);
        }
      },
      onInputStatusPush: (info) => {
        if (info) sendEvent({ event: 'input_status', raw: info });
      },
      onKickedOffLine: (info) => endLogin(String(info?.tipsDesc || info?.tipsTitle || '')),
    };
    return wrapListenerObject(listener, hooks, { onUserOnlineStatusChanged: noteOnline });
  }

  function replaceGroupList(groups) {
    cachedGroups = groups;
    groupListSeen = true;
    while (groupListWaiters.length > 0) {
      const w = groupListWaiters.shift();
      if (w.timer) clearTimeout(w.timer);
      w.resolve(groups);
    }
  }

  function groupsExcept(changed) {
    const codes = new Set(changed.map((g) => String(g?.groupCode ?? '')));
    return cachedGroups.filter((g) => !codes.has(String(g?.groupCode ?? '')));
  }

  function applyGroupListUpdate(updateType, groups) {
    switch (updateType) {
      case GroupListUpdate.REFRESH_ALL:
      case GroupListUpdate.GET_ALL:
        return replaceGroupList(groups);
      case GroupListUpdate.MODIFIED:
        if (groupListSeen) cachedGroups = [...groupsExcept(groups), ...groups];
        return;
      case GroupListUpdate.REMOVE:
        cachedGroups = groupsExcept(groups);
    }
  }

  function wrapGroupListener(listener) {
    return wrapListenerObject(listener, {
      onGroupListUpdate: (updateType, groupList) => {
        if (Array.isArray(groupList)) applyGroupListUpdate(Number(updateType), groupList);
      },
      onGroupNotifiesUpdated: (doubt, notifies) => {
        sendEvent({ event: 'group_notify', raw: { doubt: Boolean(doubt), notifies: notifies || [] } });
      },
      // V2 pushes put scalars before the notify list, so take the first array after seq.
      onGroupNotifiesUpdatedV2: (doubt, _seq, ...rest) => {
        sendEvent({ event: 'group_notify', raw: { doubt: Boolean(doubt), notifies: rest.find(Array.isArray) || [] } });
      },
      onGroupSingleScreenNotifies: (doubt, seq, notifies) => {
        const payload = { doubt: Boolean(doubt), seq: String(seq ?? ''), notifies: notifies || [] };
        resolveMatchingWaiter(sysNotifyWaiters, (w) => w.doubt === payload.doubt, payload);
        sendEvent({ event: 'group_notify', raw: payload });
      },
      onGroupSingleScreenNotifiesV2: (doubt, seq, ...rest) => {
        const payload = { doubt: Boolean(doubt), seq: String(seq ?? ''), notifies: rest.find(Array.isArray) || [] };
        resolveMatchingWaiter(sysNotifyWaiters, (w) => w.doubt === payload.doubt, payload);
        sendEvent({ event: 'group_notify', raw: payload });
      },
      onMemberInfoChange: (groupCode, changeType, members) => {
        sendEvent({ event: 'group_member_change', raw: { groupCode, changeType, members } });
      },
      onGroupDetailInfoChange: (info) => {
        if (!info) return;
        resolveMatchingWaiter(groupDetailWaiters, (w) => String(info.groupCode ?? '') === w.groupCode, info);
        sendEvent({ event: 'group_detail_change', raw: info });
      },
      onGroupAllInfoChange: (info) => {
        if (!info) return;
        resolveMatchingWaiter(groupDetailWaiters, (w) => String(info.groupCode ?? '') === w.groupCode, info);
      },
      onShutUpMemberListChanged: (groupCode, memList) => {
        resolveMatchingWaiter(
          shutListWaiters,
          (w) => String(groupCode ?? '') === w.groupCode,
          Array.isArray(memList) ? memList : [],
        );
      },
      onGetGroupBulletinListResult: (groupCode, context, result) => {
        resolveMatchingWaiter(
          bulletinWaiters,
          (w) => String(groupCode ?? '') === w.groupCode,
          { groupCode: String(groupCode ?? ''), context: String(context ?? ''), result },
        );
      },
      onGroupEssenceListChange: (groupCode) => {
        sendEvent({ event: 'group_essence_change', raw: { groupCode } });
      },
    });
  }

  function resolveMatchingWaiter(list, predicate, value) {
    for (let i = 0; i < list.length; i++) {
      const w = list[i];
      if (!predicate(w)) continue;
      removeWaiter(list, w);
      w.resolve(value);
      return;
    }
  }

  function addTimedWaiter(list, meta, timeoutMs, onTimeout) {
    let entry;
    const promise = new Promise((resolve, reject) => {
      entry = { ...meta, id: ++lastWaitId, resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeWaiter(list, entry);
        onTimeout(resolve, reject);
      }, timeoutMs);
      list.push(entry);
    });
    promise.catch(() => {});
    return { entry, promise };
  }

  // Some pushes name no request, so calls that could take each other's push share a lane and run in turn.
  function runInLane(lane, work) {
    const run = (lanes.get(lane) ?? Promise.resolve()).then(work);
    const settled = run.then(() => {}, () => {}).then(() => {
      if (lanes.get(lane) === settled) lanes.delete(lane);
    });
    lanes.set(lane, settled);
    return run;
  }

  function wrapProfileListener(listener) {
    const hooks = {
      onUserDetailInfoChanged: (info) => {
        if (!info) return;
        resolveMatchingWaiter(userDetailWaiters, (w) => String(info.uid ?? '') === w.uid, info);
      },
      onProfileDetailInfoChanged: (info) => {
        if (!info) return;
        resolveMatchingWaiter(userDetailWaiters, (w) => String(info.uid ?? '') === w.uid, info);
      },
    };
    return wrapListenerObject(listener, hooks, { onSelfStatusChanged: noteSelfStatus });
  }

  function captureProfileService(svc) {
    if (!svc || typeof svc !== 'object') return svc;
    profileService = svc;
    if (profileServiceProxies.has(svc)) return profileServiceProxies.get(svc);
    const cache = new Map();
    const proxy = nativeProxy(svc, (key) => {
      const val = Reflect.get(svc, key, svc);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'addKernelProfileListener' && args.length > 0) {
            args[0] = wrapProfileListener(args[0]);
          }
          return Reflect.apply(val, svc, args);
        });
      }
      return cache.get(key);
    });
    profileServiceProxies.set(svc, proxy);
    return proxy;
  }

  function wrapBuddyListener(listener) {
    return wrapListenerObject(listener, {
      onBuddyReqChange: (data) => {
        if (data) sendEvent({ event: 'buddy_req', raw: data });
      },
      onDoubtBuddyReqChange: (data) => {
        resolveMatchingWaiter(doubtBuddyWaiters, (w) => w.reqId === String(data?.reqId ?? ''), data);
      },
    });
  }

  function captureBuddyService(svc) {
    if (!svc || typeof svc !== 'object') return svc;
    buddyService = svc;
    if (buddyServiceProxies.has(svc)) return buddyServiceProxies.get(svc);
    const cache = new Map();
    const proxy = nativeProxy(svc, (key) => {
      const val = Reflect.get(svc, key, svc);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'addKernelBuddyListener' && args.length > 0) {
            args[0] = wrapBuddyListener(args[0]);
          }
          return Reflect.apply(val, svc, args);
        });
      }
      return cache.get(key);
    });
    buddyServiceProxies.set(svc, proxy);
    return proxy;
  }

  function captureMsgService(svc) {
    if (!svc || typeof svc !== 'object') return svc;
    msgService = svc;
    if (msgServiceProxies.has(svc)) return msgServiceProxies.get(svc);
    const cache = new Map();
    const proxy = nativeProxy(svc, (key) => {
      const val = Reflect.get(svc, key, svc);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'addKernelMsgListener' && args.length > 0) {
            args[0] = wrapMsgListener(args[0]);
          }
          return Reflect.apply(val, svc, args);
        });
      }
      return cache.get(key);
    });
    msgServiceProxies.set(svc, proxy);
    return proxy;
  }

  function captureGroupService(svc) {
    if (!svc || typeof svc !== 'object') return svc;
    groupService = svc;
    if (groupServiceProxies.has(svc)) return groupServiceProxies.get(svc);
    const cache = new Map();
    const proxy = nativeProxy(svc, (key) => {
      const val = Reflect.get(svc, key, svc);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'addKernelGroupListener' && args.length > 0) {
            args[0] = wrapGroupListener(args[0]);
          }
          return Reflect.apply(val, svc, args);
        });
      }
      return cache.get(key);
    });
    groupServiceProxies.set(svc, proxy);
    return proxy;
  }

  function wrapSessionListener(listener, sess) {
    return wrapListenerObject(listener, {
      onOpentelemetryInit: (info) => {
        if (info?.is_init && sess === session && !sessionReady) {
          sessionReady = true;
          sendEvent({ event: 'session_ready' });
        }
      },
    });
  }

  function announceLoginPage() {
    loginState.connected = true;
    sendEvent({ event: 'login_connected', fresh: !loginState.tried });
  }

  function wrapLoginListener(listener) {
    const hooks = {
      onLoginConnected: () => {
        presence.linkLost = false;
        announceLoginPage();
      },
      onQRCodeGetPicture: (info) => {
        const url = info?.qrcodeUrl || info?.qrCodeUrl || '';
        if (url) {
          // A code proves the login connection is up even when its event came before the listener.
          if (!loginState.connected) announceLoginPage();
          loginState.qrUrl = String(url);
          loginState.scanned = false;
          sendEvent({ event: 'qr_code', url: loginState.qrUrl });
        }
      },
      onQRCodeSessionUserScaned: () => {
        loginState.scanned = true;
        loginState.tried = true;
        sendEvent({ event: 'qr_scanned' });
      },
      onQRCodeLoginSucceed: (info) => recordLoginSuccess(info),
      onQuickLoginSucceed: (info) => recordLoginSuccess(info),
      onUserLoggedIn: (info) => recordLoginSuccess(info),
      onQRCodeSessionFailed: (err) => {
        loginState.lastError = err ?? 'qr_session_failed';
      },
      onLoginFailed: (err) => {
        loginState.lastError = err ?? 'login_failed';
      },
    };
    const taps = {
      onLoginDisConnected: () => {
        presence.linkLost = true;
        sendEvent({ event: 'login_disconnected' });
      },
      onLogoutSucceed: () => {
        if (loginState.uin) endLogin('');
      },
    };
    return wrapListenerObject(listener, hooks, taps);
  }

  function recordLoginSuccess(info) {
    const uin = String(info?.uin ?? info?.selfUin ?? '');
    const uid = String(info?.uid ?? info?.selfUid ?? '');
    const nick = String(info?.nick ?? info?.nickName ?? '');
    if (nick) loginState.nick = nick;
    if (!uin && !uid) return;
    loginState.tried = true;
    loginState.uin = uin || loginState.uin;
    loginState.uid = uid || loginState.uid;
    loginState.lastError = null;
    if (loginState.uin && loginState.uid) {
      loginState.qrUrl = null;
      loginState.scanned = false;
      forgetPresence();
      sendEvent({ event: 'login_ready', uin: loginState.uin, uid: loginState.uid });
    }
  }

  function captureSession(sess) {
    if (!sess || typeof sess.init !== 'function') return sess;
    if (session !== sess) {
      session = sess;
      msgService = null;
      groupService = null;
      buddyService = null;
      profileService = null;
      cachedGroups = [];
      groupListSeen = false;
      sessionReady = false;
    }
    if (sessionProxies.has(sess)) return sessionProxies.get(sess);
    const cache = new Map();
    const proxy = nativeProxy(sess, (key) => {
      const val = Reflect.get(sess, key, sess);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'init') {
            recordLoginSuccess(args[0]);
            args[3] = wrapSessionListener(args[3], sess);
          }
          const ret = Reflect.apply(val, sess, args);
          if (key === 'getMsgService') return captureMsgService(ret);
          if (key === 'getGroupService') return captureGroupService(ret);
          if (key === 'getBuddyService') return captureBuddyService(ret);
          if (key === 'getProfileService') return captureProfileService(ret);
          return ret;
        });
      }
      return cache.get(key);
    });
    sessionProxies.set(sess, proxy);
    return proxy;
  }

  function captureLoginService(svc) {
    if (!svc || typeof svc !== 'object') return svc;
    loginService = svc;
    if (loginServiceProxies.has(svc)) return loginServiceProxies.get(svc);
    const cache = new Map();
    const proxy = nativeProxy(svc, (key) => {
      const val = Reflect.get(svc, key, svc);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!cache.has(key)) {
        cache.set(key, (...args) => {
          if (key === 'addKernelLoginListener' && args.length > 0) {
            args[0] = wrapLoginListener(args[0]);
          }
          return Reflect.apply(val, svc, args);
        });
      }
      return cache.get(key);
    });
    loginServiceProxies.set(svc, proxy);
    return proxy;
  }

  function getLoginService() {
    if (loginService) return loginService;
    const cls = realExports.NodeIKernelLoginService;
    if (cls && typeof cls.get === 'function') loginService = cls.get();
    if (!loginService) throw new Error('login service unavailable');
    return loginService;
  }

  function requireSession() {
    if (!session) throw new Error('wrapper session unavailable');
    return session;
  }

  function getMsgService() {
    if (msgService) return msgService;
    return requireSession().getMsgService();
  }

  function getGroupService() {
    if (groupService) return groupService;
    return requireSession().getGroupService();
  }

  const services = {
    __proto__: null,
    helper: () => helperService,
    msg: () => getMsgService(),
    group: () => getGroupService(),
    buddy: (sess) => sess.getBuddyService?.(),
    profile: (sess) => profileService || sess.getProfileService?.(),
    profile_like: (sess) => sess.getProfileLikeService?.(),
    rich_media: (sess) => sess.getRichMediaService?.(),
    ticket: (sess) => sess.getTicketService?.(),
    tip_off: (sess) => sess.getTipOffService?.(),
    online_status: (sess) => sess.getOnlineStatusService?.(),
    file_bridge: (sess) => sess.getFileBridgeHostService?.(),
    recent_contact: (sess) => sess.getRecentContactService?.(),
    robot: (sess) => sess.getRobotService?.(),
    collection: (sess) => sess.getCollectionService?.(),
    album: (sess) => sess.getAlbumService?.(),
    flash: (sess) => sess.getFlashTransferService?.(),
  };

  function unsupported(what, reason) {
    const e = new Error(`${what} is not supported by the desktop host: ${reason}`);
    e.unsupported = true;
    return e;
  }

  function callService(service, name, ...args) {
    const svc = services[service]?.(requireSession());
    if (typeof svc?.[name] !== 'function') throw unsupported(`${service}.${name}`, 'this kernel build has no such method');
    return svc[name](...args);
  }

  function failIfRejected(ret, call) {
    const code = [ret?.result, ret?.errCode].find((c) => typeof c === 'number' && c !== 0);
    if (code !== undefined) throw new Error(`${call} failed: ${code} ${ret.errMsg || ''}`);
  }

  function fileMd5AndSize(filePath) {
    const data = fs.readFileSync(filePath);
    const md5 = crypto.createHash('md5').update(data).digest('hex');
    return { md5, size: data.length };
  }

  function copyToRichMediaPath(svc, srcPath, md5, fileName, elementType, subType) {
    if (typeof svc.getRichMediaFilePathForGuild !== 'function') return srcPath;
    const dest = svc.getRichMediaFilePathForGuild({
      md5HexStr: md5,
      fileName,
      elementType,
      elementSubType: subType,
      thumbSize: 0,
      needCreate: true,
      downloadType: 1,
      file_uuid: '',
    });
    if (!dest) return srcPath;
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.copyFileSync(srcPath, dest);
    return dest;
  }

  function contentName(md5, srcPath) {
    return `${md5}${path.extname(srcPath)}`;
  }

  // Video thumbnails live in the Thumb sibling of the video's Ori directory.
  function placeVideoThumb(videoPath, videoMd5, srcThumb) {
    const marker = `${path.sep}Ori${path.sep}`;
    const thumbDir = path.dirname(videoPath.replace(marker, `${path.sep}Thumb${path.sep}`));
    fs.mkdirSync(thumbDir, { recursive: true });
    const dest = path.join(thumbDir, `${videoMd5}_0.png`);
    fs.copyFileSync(srcThumb, dest);
    const { md5, size } = fileMd5AndSize(dest);
    return { path: dest, md5, size };
  }

  async function prepareElement(el, ntPeer) {
    const svc = getMsgService();
    if (el?.elementType === 2 && el.picElement?.sourcePath) {
      const pic = el.picElement;
      const srcPath = String(pic.sourcePath);
      const { md5, size } = fileMd5AndSize(srcPath);
      const fileName = contentName(md5, srcPath);
      const mediaPath = copyToRichMediaPath(svc, srcPath, md5, fileName, 2, Number(pic.picSubType || 0));
      return {
        elementType: 2,
        elementId: '',
        picElement: {
          md5HexStr: md5,
          fileSize: String(size),
          picWidth: Number(pic.picWidth || 0),
          picHeight: Number(pic.picHeight || 0),
          fileName,
          sourcePath: mediaPath,
          original: true,
          picType: Number(pic.picType || 1000),
          picSubType: Number(pic.picSubType || 0),
          fileUuid: '',
          fileSubId: '',
          thumbFileSize: 0,
          summary: String(pic.summary || ''),
        },
      };
    }
    if (el?.elementType === 3 && el.fileElement?.filePath) {
      const f = el.fileElement;
      const srcPath = String(f.filePath);
      const stat = fs.statSync(srcPath);
      return {
        elementType: 3,
        elementId: '',
        fileElement: {
          fileName: f.fileName || path.basename(srcPath),
          folderId: String(f.folderId || ''),
          filePath: srcPath,
          fileSize: String(stat.size),
        },
      };
    }
    if (el?.elementType === 4 && el.pttElement?.filePath) {
      const ptt = el.pttElement;
      const srcPath = String(ptt.filePath);
      const { md5, size } = fileMd5AndSize(srcPath);
      const fileName = contentName(md5, srcPath);
      const mediaPath = copyToRichMediaPath(svc, srcPath, md5, fileName, 4, 0);
      return {
        elementType: 4,
        elementId: '',
        pttElement: {
          fileName,
          filePath: mediaPath,
          md5HexStr: md5,
          fileSize: String(size),
          duration: Number(ptt.duration || 1),
          formatType: 1,
          voiceType: 1,
          voiceChangeType: 0,
          canConvert2Text: true,
          waveAmplitudes: [0, 18, 9, 23, 16, 17, 16, 15, 44, 17, 24, 20, 14, 15, 17],
          fileSubId: '',
          playState: 1,
          autoConvertText: 0,
          storeID: 0,
          otherBusinessInfo: { aiVoiceType: 0 },
        },
      };
    }
    if (el?.elementType === 5 && el.videoElement?.filePath && el.videoElement?.thumbPath) {
      const vid = el.videoElement;
      const srcPath = String(vid.filePath);
      const { md5, size } = fileMd5AndSize(srcPath);
      const fileName = contentName(md5, srcPath);
      const mediaPath = copyToRichMediaPath(svc, srcPath, md5, fileName, 5, 0);
      const thumb = placeVideoThumb(mediaPath, md5, String(vid.thumbPath));
      return {
        elementType: 5,
        elementId: '',
        videoElement: {
          fileName,
          filePath: mediaPath,
          videoMd5: md5,
          thumbMd5: thumb.md5,
          fileTime: Number(vid.fileTime || 0),
          thumbPath: new Map([[0, thumb.path]]),
          thumbSize: thumb.size,
          thumbWidth: Number(vid.thumbWidth || 0),
          thumbHeight: Number(vid.thumbHeight || 0),
          fileSize: String(size),
        },
      };
    }
    if (el?.elementType === 7 && el.replyElement?.replayMsgId) {
      const rep = { ...el.replyElement };
      if ((!rep.replayMsgSeq || rep.replayMsgSeq === '0') && typeof svc.getMsgsByMsgId === 'function') {
        try {
          const res = await svc.getMsgsByMsgId(ntPeer, [String(rep.replayMsgId)]);
          const target = res?.msgList?.[0];
          if (target) {
            rep.replayMsgSeq = String(target.msgSeq ?? '0');
            rep.senderUin = String(target.senderUin ?? '');
            rep.senderUinStr = String(target.senderUin ?? '');
            rep.replyMsgClientSeq = String(target.clientSeq ?? '');
          }
        } catch {}
      }
      return { elementType: 7, elementId: '', replyElement: rep };
    }
    return el;
  }

  async function rpcSendMsg(call) {
    const svc = getMsgService();
    const ntPeer = toNtPeer(call.peer);
    let uniqueId = '';
    if (ntPeer.chatType !== 100) {
      try {
        const msf = requireSession().getMSFService?.();
        if (typeof svc.generateMsgUniqueId === 'function' && msf?.getServerTime) {
          uniqueId = String(await svc.generateMsgUniqueId(ntPeer.chatType, msf.getServerTime()));
          if (uniqueId) ntPeer.guildId = uniqueId;
        }
      } catch {}
    }

    const rawElements = Array.isArray(call.elements) ? call.elements : [];
    const elements = [];
    for (const el of rawElements) {
      elements.push(await prepareElement(el, ntPeer));
    }

    const waitMs = Number(call.wait_ms) > 0 ? Number(call.wait_ms) : SEND_WAIT_MS;
    const { entry, promise: waitPromise } = addTimedWaiter(
      sendWaiters,
      { peerUid: ntPeer.peerUid, uniqueId },
      waitMs,
      (_res, reject) => reject(new Error('sendMsg confirmation timed out')),
    );

    try {
      // The host may confirm a file send long before sendMsg itself resolves.
      const called = Promise.resolve(svc.sendMsg('0', ntPeer, elements, new Map())).then((ret) => {
        if (ret && typeof ret.result === 'number' && ret.result !== 0) {
          throw new Error(`sendMsg failed: ${ret.errMsg || ret.result}`);
        }
        return waitPromise;
      });
      called.catch(() => {});
      return await Promise.race([waitPromise, called]);
    } finally {
      removeWaiter(sendWaiters, entry);
    }
  }

  async function rpcMultiForward(call) {
    const srcPeer = toNtPeer(call.src);
    const dstPeer = toNtPeer(call.dst);
    const queuedAt = Date.now();
    return await runInLane(`forward:${dstPeer.peerUid}`, () => {
      const queuedMs = Date.now() - queuedAt;
      // The caller recalls the staged messages when it gives up, so a late start would send a broken card.
      if (queuedMs > FORWARD_LANE_WAIT_MS) throw new Error('an earlier forward to this chat is still pending');
      return multiForward(srcPeer, dstPeer, call.msg_ids || [], SEND_WAIT_MS - queuedMs);
    });
  }

  async function multiForward(srcPeer, dstPeer, msgIds, waitMs) {
    const infos = msgIds.map((id) => ({ msgId: String(id), senderShowName: loginState.nick || '' }));
    const { entry, promise } = addTimedWaiter(forwardWaiters, { peerUid: dstPeer.peerUid }, waitMs, (_res, reject) =>
      reject(new Error('multiForward confirmation timed out')),
    );
    try {
      const ret = await getMsgService().multiForwardMsgWithComment(infos, srcPeer, dstPeer, [], new Map());
      failIfRejected(ret, 'multiForward');
      return await promise;
    } finally {
      removeWaiter(forwardWaiters, entry);
    }
  }

  async function awaitMediaPush(key, waitMs, startDownload) {
    let entry;
    const waitPromise = new Promise((resolve, reject) => {
      entry = { resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeMediaWaiter(key, entry);
        reject(new Error('rich media download timed out'));
      }, waitMs);
      const list = mediaWaiters.get(key) || [];
      list.push(entry);
      mediaWaiters.set(key, list);
    });
    waitPromise.catch(() => {});
    try {
      await startDownload();
      return await waitPromise;
    } finally {
      removeMediaWaiter(key, entry);
    }
  }

  async function rpcDownloadMedia(call) {
    const params = call.params || {};
    const key = `${params.msgId ?? ''}:${params.elementId ?? ''}`;
    return await awaitMediaPush(key, MEDIA_WAIT_MS, () => getMsgService().downloadRichMedia(params));
  }

  async function friendCategories() {
    let listed;
    try {
      listed = await callService('buddy', 'getBuddyListV2', '0', true, 0);
    } catch {
      listed = await callService('buddy', 'getBuddyListV2', '0', 0);
    }
    failIfRejected(listed, 'getBuddyListV2');
    if (!Array.isArray(listed?.data)) throw new Error('getBuddyListV2 returned no friend list');
    return listed.data;
  }

  async function rpcGetFriends() {
    const sess = requireSession();
    const buddy = sess.getBuddyService();
    if (typeof buddy.getBuddyListV2 === 'function') {
      const cats = await friendCategories();
      const uids = cats.flatMap((c) => (Array.isArray(c?.buddyUids) ? c.buddyUids : []));
      if (uids.length === 0) return [];
      const prof = sess.getProfileService();
      const infoMap = await prof.getCoreAndBaseInfo('nodeStore', uids);
      const items = infoMap instanceof Map ? Array.from(infoMap.values()) : Object.values(infoMap || {});
      if (items.length === 0) throw new Error('the host returned no profiles for its friend list');
      return items.map((v) => ({
        uin: String(v?.uin ?? ''),
        uid: String(v?.uid ?? ''),
        nick: String(v?.coreInfo?.nick ?? v?.nick ?? ''),
        remark: String(v?.coreInfo?.remark ?? v?.remark ?? ''),
      }));
    }
    return await buddy.getBuddyList(false);
  }

  async function rpcGetGroups(force = false) {
    const grp = getGroupService();
    let entry;
    const waitPromise = new Promise((resolve) => {
      entry = { resolve, timer: null };
      entry.timer = setTimeout(() => {
        removeWaiter(groupListWaiters, entry);
        resolve(groupListSeen ? cachedGroups : null);
      }, GROUP_LIST_WAIT_MS);
      groupListWaiters.push(entry);
    });
    try {
      const ret = await grp.getGroupList(force);
      if (Array.isArray(ret) && ret.length > 0) {
        removeWaiter(groupListWaiters, entry);
        cachedGroups = ret;
        groupListSeen = true;
        return ret;
      }
      const listed = await waitPromise;
      if (listed === null) throw new Error('group list has not loaded from the host yet');
      return listed;
    } finally {
      removeWaiter(groupListWaiters, entry);
    }
  }

  async function ownProfile() {
    const uid = String(loginState.uid || '');
    if (!uid) return null;
    const raw = await callService('profile', 'getCoreAndBaseInfo', 'nodeStore', [uid]);
    return (raw instanceof Map ? raw.get(uid) : raw?.[uid]) ?? null;
  }

  async function rpcGetSelfInfo() {
    const own = await ownProfile().catch(() => null);
    const nick = String(own?.coreInfo?.nick ?? own?.nick ?? '');
    if (nick) loginState.nick = nick;
    if (!loginState.nick && loginState.uin) {
      try {
        const list = await getLoginService().getLoginList();
        const items = Array.isArray(list?.LocalLoginInfoList) ? list.LocalLoginInfoList : [];
        const matched = items.find((a) => String(a?.uin ?? '') === String(loginState.uin));
        if (matched?.nickName) loginState.nick = String(matched.nickName);
      } catch {}
    }
    return { uin: loginState.uin, uid: loginState.uid, nickname: loginState.nick };
  }

  function mapToEntries(mapLike) {
    if (mapLike instanceof Map) return Array.from(mapLike.entries());
    if (mapLike && typeof mapLike === 'object') return Object.entries(mapLike);
    return [];
  }

  async function helperGetPskey(domains) {
    const list = Array.isArray(domains) && domains.length > 0 ? domains.map(String) : ['qun.qq.com'];
    const res = await callService('tip_off', 'getPskey', list, true);
    failIfRejected(res, 'getPskey');
    const mapObj = Object.fromEntries(mapToEntries(res?.domainPskeyMap));
    const missing = list.filter((d) => !mapObj[d]);
    if (missing.length > 0) throw new Error(`host returned no pskey for ${missing.join(', ')}`);
    return { domainPskeyMap: mapObj, uin: loginState.uin || '' };
  }

  async function fetchPskeyValue(domain) {
    const res = await helperGetPskey([domain]);
    return String(res?.domainPskeyMap?.[domain] ?? '');
  }

  // Redirects are followed only to https *.qq.com hosts.
  function nextJump(res, url) {
    const loc = res.statusCode >= 300 && res.statusCode < 400 ? res.headers.location : null;
    if (!loc) return null;
    try {
      const next = new URL(loc, url);
      return next.protocol === 'https:' && next.hostname.endsWith('.qq.com') ? next.href : null;
    } catch {
      return null;
    }
  }

  function collectCookies(res, cookies) {
    for (const line of res.headers['set-cookie'] || []) {
      const pair = String(line).split(';')[0];
      const eq = pair.indexOf('=');
      if (eq > 0 && eq < pair.length - 1) cookies[pair.slice(0, eq).trim()] = pair.slice(eq + 1);
    }
  }

  function jumpCookies(url, cookies, hopsLeft, deadline) {
    return new Promise((resolve, reject) => {
      const left = deadline - Date.now();
      if (left <= 0) return reject(new Error('ptlogin jump timed out'));
      const req = https.get(url, { timeout: left }, (res) => {
        res.resume();
        collectCookies(res, cookies);
        const next = hopsLeft > 0 ? nextJump(res, url) : null;
        if (!next) return resolve(cookies);
        jumpCookies(next, cookies, hopsLeft - 1, deadline).then(resolve, reject);
      });
      req.on('timeout', () => req.destroy(new Error('ptlogin jump timed out')));
      req.on('error', (e) => reject(new Error(`ptlogin jump failed: ${e?.code || e?.message || e}`)));
    });
  }

  async function helperGetSkey() {
    const uin = String(loginState.uin || '');
    if (!uin) throw new Error('not logged in');
    const key = await callService('ticket', 'forceFetchClientKey', '');
    if (!key?.clientKey || Number(key.result ?? 0) !== 0) {
      throw new Error(`forceFetchClientKey failed: ${key?.result ?? 'no reply'} ${key?.errMsg || ''}`);
    }
    const u1 = encodeURIComponent(`https://qun.qq.com/${uin}/infocenter`);
    const keyIndex = encodeURIComponent(String(key.keyIndex || 19));
    const url = `${PTLOGIN_JUMP}?ptlang=1033&clientuin=${uin}&clientkey=${encodeURIComponent(String(key.clientKey))}&u1=${u1}&keyindex=${keyIndex}`;
    const cookies = await jumpCookies(url, {}, MAX_JUMP_HOPS, Date.now() + JUMP_BUDGET_MS);
    if (!cookies.skey) throw new Error('ptlogin jump returned no skey');
    return { uin, skey: cookies.skey };
  }

  async function helperGetFriendsWithCategory() {
    const cats = await friendCategories();
    const allUids = cats.flatMap((c) => (Array.isArray(c?.buddyUids) ? c.buddyUids : []));
    const infoMap = new Map();
    if (allUids.length > 0) {
      const raw = await callService('profile', 'getCoreAndBaseInfo', 'nodeStore', allUids);
      for (const [k, v] of mapToEntries(raw)) infoMap.set(String(k), v);
    }
    return cats.map((c) => ({
      categoryId: Number(c?.categoryId ?? 0),
      categoryName: String(c?.categroyName ?? c?.categoryName ?? ''),
      categoryMbCount: Number(c?.categroyMbCount ?? c?.categoryMbCount ?? (c?.buddyUids?.length || 0)),
      categorySortId: c?.categorySortId,
      onlineCount: c?.onlineCount,
      buddyList: (Array.isArray(c?.buddyUids) ? c.buddyUids : []).map((uid) => {
        const info = infoMap.get(String(uid)) || {};
        return {
          uin: String(info?.uin ?? ''),
          uid: String(uid),
          nick: String(info?.coreInfo?.nick ?? info?.nick ?? ''),
          remark: String(info?.coreInfo?.remark ?? info?.remark ?? ''),
          sex: info?.baseInfo?.sex,
          age: info?.baseInfo?.age,
          qid: info?.baseInfo?.qid,
        };
      }),
    }));
  }

  async function profileByUin(uin) {
    const prof = profileService || requireSession().getProfileService();
    if (!uin || typeof prof.getUserDetailInfoByUin !== 'function') return null;
    try {
      const ret = await prof.getUserDetailInfoByUin(String(uin));
      return Number(ret?.result ?? 0) === 0 && ret?.detail ? ret.detail : null;
    } catch {
      return null;
    }
  }

  async function userDetailByUin(uin) {
    const detail = await profileByUin(uin);
    if (!detail) throw new Error(`profile of ${uin} not available from the host`);
    return { uin: String(uin), uid: String(detail.uid ?? ''), core: detail.simpleInfo ?? null, detail };
  }

  async function helperGetUserDetail(uid, uin) {
    if (!uid) return await userDetailByUin(uin);
    const prof = profileService || requireSession().getProfileService();
    let core = null;
    try {
      const raw = await prof.getCoreAndBaseInfo('nodeStore', [String(uid)]);
      core = raw instanceof Map ? raw.get(String(uid)) : raw?.[String(uid)];
    } catch {}
    const { entry, promise } = addTimedWaiter(userDetailWaiters, { uid: String(uid) }, 2500, (res) => res(null));
    try {
      const ret = await callService('profile', 'getUserDetailInfo', String(uid));
      const detail = ret && ret.uid ? ret : await promise;
      if (!detail && uin) {
        const byUin = await profileByUin(uin);
        if (byUin) return { uin: String(uin), uid: String(uid), core: core ?? byUin.simpleInfo ?? null, detail: byUin };
      }
      return { uin: String(uin ?? ''), uid: String(uid), core, detail };
    } finally {
      removeWaiter(userDetailWaiters, entry);
    }
  }

  async function helperGetGroupDetail(groupCode) {
    const code = String(groupCode);
    if (cachedGroups.length === 0) {
      try { await rpcGetGroups(); } catch {}
    }
    const summary = cachedGroups.find((g) => String(g?.groupCode ?? '') === code) || null;
    const { entry, promise } = addTimedWaiter(groupDetailWaiters, { groupCode: code }, 2500, (res) => res(null));
    try {
      const ret = await callService('group', 'getGroupDetailInfo', code, 0);
      const detail = ret && ret.groupCode ? ret : await promise;
      return { summary, detail };
    } finally {
      removeWaiter(groupDetailWaiters, entry);
    }
  }

  async function helperGetGroupShutList(groupCode) {
    const all = await callService('group', 'getAllMemberList', String(groupCode), false);
    failIfRejected(all, 'getAllMemberList');
    const infos = all?.result?.infos;
    if (!infos) throw new Error('getAllMemberList returned no member list');
    const nowSec = Math.floor(Date.now() / 1000);
    return mapToEntries(infos)
      .map(([, m]) => m)
      .filter((m) => Number(m?.shutUpTime ?? 0) > nowSec);
  }

  function pushTimeout(what, waitMs) {
    return (_res, reject) => reject(new Error(`${what} did not arrive from the host within ${waitMs} ms`));
  }

  async function helperGetSystemMsg(doubtArg) {
    const doubt = doubtArg === true;
    const { entry, promise } = addTimedWaiter(sysNotifyWaiters, { doubt }, PUSH_WAIT_MS, pushTimeout('group system messages', PUSH_WAIT_MS));
    try {
      const ret = await callService('group', 'getSingleScreenNotifies', doubt, '0', 20);
      if (Array.isArray(ret?.notifies)) return { ...ret, doubt };
      failIfRejected(ret, 'getSingleScreenNotifies');
      return await promise;
    } finally {
      removeWaiter(sysNotifyWaiters, entry);
    }
  }

  async function helperGetDoubtBuddyReq(count) {
    const reqId = String(Date.now());
    const what = 'doubtful friend requests';
    const { entry, promise } = addTimedWaiter(doubtBuddyWaiters, { reqId }, PUSH_WAIT_MS, pushTimeout(what, PUSH_WAIT_MS));
    try {
      const ret = await callService('buddy', 'getDoubtBuddyReq', reqId, Number(count) || 50, '');
      failIfRejected(ret, 'getDoubtBuddyReq');
      return await promise;
    } finally {
      removeWaiter(doubtBuddyWaiters, entry);
    }
  }

  async function helperAddFavEmoji(req) {
    const emojiPath = String(req?.emojiPath || '');
    if (!emojiPath) throw new Error('addFavEmoji needs a staged file');
    const { md5, size } = fileMd5AndSize(emojiPath);
    return await callService('msg', 'addFavEmoji', {
      emojiId: String(req.emojiId ?? ''),
      packageId: Number(req.packageId) || 0,
      emojiPath,
      fileSize: size,
      fileName: String(req.fileName || '') || path.basename(emojiPath),
      md5,
      isMarkFace: Boolean(req.isMarkFace),
      isOrigin: req.isOrigin !== false,
    });
  }

  async function helperGetGroupBulletins(groupCode) {
    const code = String(groupCode);
    const pskey = await fetchPskeyValue('qun.qq.com');
    const { entry, promise } = addTimedWaiter(bulletinWaiters, { groupCode: code }, PUSH_WAIT_MS, pushTimeout('group notices', PUSH_WAIT_MS));
    try {
      const ret = await callService('group', 'getGroupBulletinList', code, pskey, '', {
        startIndex: -1,
        num: 20,
        needInstructionsForJoinGroup: 0,
        needPublisherInfo: 1,
      });
      failIfRejected(ret, 'getGroupBulletinList');
      return await promise;
    } finally {
      removeWaiter(bulletinWaiters, entry);
    }
  }

  async function uploadNoticeImage(groupCode, pskey, imagePath) {
    const uploaded = await callService('group', 'uploadGroupBulletinPic', groupCode, pskey, imagePath);
    failIfRejected(uploaded, 'uploadGroupBulletinPic');
    if (!uploaded?.picInfo) throw new Error('uploadGroupBulletinPic returned no picture');
    return uploaded.picInfo;
  }

  async function helperPublishGroupBulletin(groupCode, content, imagePath, pinned, confirmRequired) {
    const code = String(groupCode);
    const pskey = await fetchPskeyValue('qun.qq.com');
    const picInfo = imagePath ? await uploadNoticeImage(code, pskey, String(imagePath)) : undefined;
    return await callService('group', 'publishGroupBulletin', code, pskey, {
      // The kernel expects the notice text percent-encoded.
      text: encodeURIComponent(String(content ?? '')),
      picInfo,
      oldFeedsId: '',
      pinned: Number(pinned ?? 0),
      confirmRequired: Number(confirmRequired ?? 1),
    });
  }

  async function helperDeleteGroupBulletin(groupCode, noticeId) {
    const pskey = await fetchPskeyValue('qun.qq.com');
    return await callService('group', 'deleteGroupBulletin', String(groupCode), pskey, String(noticeId ?? ''));
  }

  async function helperGetGroupFsInfo(groupCode) {
    const code = String(groupCode);
    const space = await callService('rich_media', 'getGroupSpace', code);
    failIfRejected(space, 'getGroupSpace');
    const usage = space?.groupSpaceResult;
    if (!usage || Number(usage.retCode ?? 0) !== 0) {
      throw new Error(`getGroupSpace failed: ${usage?.retCode ?? 'no usage in the reply'} ${usage?.retMsg || ''}`);
    }
    const counts = await callService('rich_media', 'batchGetGroupFileCount', [code]);
    failIfRejected(counts, 'batchGetGroupFileCount');
    const fileCount = counts?.groupFileCounts?.[0];
    if (fileCount == null) throw new Error('batchGetGroupFileCount returned no count');
    return { space, fileCount: Number(fileCount) };
  }

  async function helperDownloadGroupFile(groupCode, fileModelId) {
    const modelId = String(fileModelId ?? '');
    // The host writes model id 0 for files outside any listing, so it would match an unrelated download.
    if (!modelId || modelId === '0') throw new Error('downloadGroupFile needs the model id of a listed file');
    const peer = { chatType: 2, peerUid: String(groupCode), guildId: '' };
    const info = await awaitMediaPush(`model:${modelId}`, GROUP_FILE_WAIT_MS, async () => {
      const ret = await callService('rich_media', 'downloadFileForModelId', peer, [modelId], '');
      failIfRejected(ret, 'downloadFileForModelId');
    });
    const code = String(info.fileErrCode ?? '0');
    const filePath = String(info.filePath || '');
    if (code !== '0' || !filePath) {
      throw new Error(`group file download failed: ${code} ${info.fileErrMsg || info.clientMsg || 'no file path'}`);
    }
    return { filePath };
  }

  async function helperGetGroupFileList(groupCode, req) {
    const code = String(groupCode);
    const form = {
      sortType: Number(req?.sortType ?? 1),
      fileCount: Number(req?.fileCount ?? 50),
      startIndex: Number(req?.startIndex ?? 0),
      sortOrder: Number(req?.sortOrder ?? 2),
      showOnlinedocFolder: Number(req?.showOnlinedocFolder ?? 0),
    };
    if (req?.folderId) form.folderId = String(req.folderId);
    const waiter = { reqId: '' };
    const { entry, promise } = addTimedWaiter(groupFileWaiters, waiter, PUSH_WAIT_MS, pushTimeout('group file list', PUSH_WAIT_MS));
    try {
      const reqId = await callService('rich_media', 'getGroupFileList', code, form);
      failIfRejected(reqId, 'getGroupFileList');
      if (typeof reqId === 'string' && reqId.length > 0) entry.reqId = reqId;
      else if (typeof reqId === 'number' && reqId > 0) entry.reqId = String(reqId);
      else if (reqId && typeof reqId === 'object' && Array.isArray(reqId.item || reqId.items)) return reqId;
      const info = await promise;
      if (info && typeof info.retCode === 'number' && info.retCode !== 0) {
        throw new Error(`getGroupFileList retCode=${info.retCode} ${info.retMsg || ''}`);
      }
      return info;
    } finally {
      removeWaiter(groupFileWaiters, entry);
    }
  }

  async function helperOcrImage(imagePath) {
    return await runInLane('ocr', () => recognizeText(String(imagePath)));
  }

  async function recognizeText(imagePath) {
    const { entry, promise } = addTimedWaiter(ocrWaiters, {}, OCR_WAIT_MS, pushTimeout('OCR result', OCR_WAIT_MS));
    try {
      const ret = await callService('rich_media', 'getScreenOCR', imagePath);
      const rejected = typeof ret?.result === 'number' && ret.result !== 0;
      const lines = [ret?.ocrResult, ret?.texts, ret?.result].some(Array.isArray);
      if (rejected || lines) return ret;
      return await promise;
    } finally {
      removeWaiter(ocrWaiters, entry);
    }
  }

  async function helperOnlineDevices() {
    const { entry, promise } = addTimedWaiter(onlineDevWaiters, {}, PUSH_WAIT_MS, pushTimeout('online device list', PUSH_WAIT_MS));
    try {
      const ret = await callService('msg', 'getOnLineDev');
      failIfRejected(ret, 'getOnLineDev');
      return { result: 0, onLineDev: await promise };
    } finally {
      removeWaiter(onlineDevWaiters, entry);
    }
  }

  async function ownMiniProfile(nick, longNick, sex) {
    const own = await ownProfile();
    const base = own?.baseInfo;
    const shownNick = nick || String(own?.coreInfo?.nick ?? '');
    if (!base || !shownNick) throw new Error('own profile not available from the host');
    return {
      nick: shownNick,
      longNick: longNick || String(base.longNick ?? ''),
      sex: sex ?? Number(base.sex ?? 0),
      birthday: {
        birthday_year: String(base.birthday_year ?? 0),
        birthday_month: String(base.birthday_month ?? 0),
        birthday_day: String(base.birthday_day ?? 0),
      },
      location: undefined,
    };
  }

  // Empty fields mean unchanged; unsupported fields are refused before anything is written.
  async function helperEditProfile(profile) {
    const p = profile || {};
    for (const field of ['company', 'college', 'email']) {
      if (String(p[field] || '')) throw unsupported(`setting the profile ${field}`, 'modifyDesktopMiniProfile has no such field');
    }
    const nick = String(p.nick || '');
    const longNick = String(p.longNick || '');
    const sex = p.sex ?? undefined;
    if (sex !== undefined && ![0, 1, 2].includes(sex)) throw new Error('sex must be 0, 1 or 2');
    if (!nick && sex === undefined) {
      return longNick ? await callService('profile', 'setLongNick', longNick) : { result: 0 };
    }
    const edited = await ownMiniProfile(nick, longNick, sex);
    const ret = await callService('profile', 'modifyDesktopMiniProfile', edited);
    if (ret?.result === 0) loginState.nick = edited.nick;
    return ret;
  }

  async function helperForwardSingle(msgId, srcPeer, dstPeer) {
    return await callService('msg', 'forwardMsg', [String(msgId)], srcPeer, [dstPeer], new Map());
  }

  const ONLINE_FILE_ELEMENT = 23;
  const ONLINE_FOLDER_ELEMENT = 30;
  const ONLINE_FILE_POLLS = 10;
  const ONLINE_FILE_POLL_MS = 1000;

  async function onlineFileMsgs(peer) {
    const ret = await callService('msg', 'getOnlineFileMsgs', peer);
    return Array.isArray(ret?.msgList) ? ret.msgList : [];
  }

  // Every send is staged under its own path, which tells it apart from transfers with the same file name.
  function onlineFileElement(msg, type, src) {
    return (msg?.elements || []).find(
      (el) => el?.elementType === type && path.normalize(String(el.fileElement?.filePath || '')) === path.normalize(src),
    );
  }

  async function helperSendOnlineFile(peer, filePath, fileName) {
    const src = String(filePath || '');
    if (!src) throw new Error('sendOnlineFile needs a staged file');
    const name = String(fileName || '') || path.basename(src);
    return await sendOnlineElement(peer, ONLINE_FILE_ELEMENT, src, name, String(fs.statSync(src).size));
  }

  async function helperSendOnlineFolder(peer, folderPath, folderName) {
    const src = String(folderPath || '');
    if (!src || !fs.statSync(src).isDirectory()) throw new Error('sendOnlineFolder needs a staged folder');
    const name = String(folderName || '') || path.basename(src);
    return await sendOnlineElement(peer, ONLINE_FOLDER_ELEMENT, src, name, '');
  }

  // The kernel never settles this send, so the new message is found by polling the online file list.
  async function sendOnlineElement(peer, type, src, name, size) {
    const before = new Set((await onlineFileMsgs(peer)).map((m) => String(m.msgId)));
    const element = {
      elementType: type,
      elementId: '',
      fileElement: { fileName: name, filePath: src, fileSize: size },
    };
    let failure = null;
    Promise.resolve(getMsgService().sendMsg('0', peer, [element], new Map()))
      .then((ret) => failIfRejected(ret, 'sendMsg'))
      .catch((e) => {
        failure = e instanceof Error ? e : new Error(String(e));
      });
    for (let i = 0; i < ONLINE_FILE_POLLS; i++) {
      await new Promise((resolve) => setTimeout(resolve, ONLINE_FILE_POLL_MS));
      if (failure) throw failure;
      const sent = (await onlineFileMsgs(peer)).find(
        (m) => !before.has(String(m.msgId)) && onlineFileElement(m, type, src),
      );
      if (sent) return { msgId: String(sent.msgId), elementId: String(onlineFileElement(sent, type, src).elementId || '') };
    }
    throw new Error('the online transfer never showed up in the chat');
  }

  async function helperSendPoke(peer, targetUin, chatId) {
    return await callService('msg', 'sendNudge', peer, String(targetUin), String(chatId));
  }

  const helperService = {
    getPskey: helperGetPskey,
    getSkey: helperGetSkey,
    getFriendsWithCategory: helperGetFriendsWithCategory,
    getUserDetail: helperGetUserDetail,
    getGroupDetail: helperGetGroupDetail,
    getGroupShutList: helperGetGroupShutList,
    getSystemMsg: helperGetSystemMsg,
    getGroupBulletins: helperGetGroupBulletins,
    publishGroupBulletin: helperPublishGroupBulletin,
    deleteGroupBulletin: helperDeleteGroupBulletin,
    getGroupFsInfo: helperGetGroupFsInfo,
    getGroupFileList: helperGetGroupFileList,
    downloadGroupFile: helperDownloadGroupFile,
    editProfile: helperEditProfile,
    ocrImage: helperOcrImage,
    forwardSingle: helperForwardSingle,
    sendPoke: helperSendPoke,
    getDoubtBuddyReq: helperGetDoubtBuddyReq,
    addFavEmoji: helperAddFavEmoji,
    sendOnlineFile: helperSendOnlineFile,
    sendOnlineFolder: helperSendOnlineFolder,
  };

  // Desktop counterparts for host calls whose kernel API differs from what the engine sends.
  const serviceSubstitutes = {
    'msg.getOnLineDev': helperOnlineDevices,
    'profile.modifySelfProfile': helperEditProfile,
  };

  function groupNotifyOperation(p) {
    if (p.notify_type == null || p.group_id == null) {
      throw new Error('group request flag lacks its type and group; take a fresh flag from the request event');
    }
    return {
      operateType: p.approve ? 1 : 2,
      targetMsg: {
        seq: String(p.flag || ''),
        type: Number(p.notify_type),
        groupCode: String(p.group_id),
        postscript: String(p.reason || ' '),
      },
    };
  }

  // Each source knows only some accounts, so the next one is asked for the rest.
  async function convertIds(ids, sources, isKnown) {
    const out = {};
    let failure = null;
    for (const source of sources) {
      const missing = ids.filter((id) => !out[id]);
      if (missing.length === 0) return out;
      try {
        const found = mapToEntries(await source(missing)).filter(([, v]) => isKnown(v));
        for (const [k, v] of found) out[String(k)] = String(v);
      } catch (e) {
        failure = e;
      }
    }
    if (failure && Object.keys(out).length === 0) throw failure;
    return out;
  }

  async function rpcUidToUin(uids) {
    const sess = requireSession();
    const sources = [
      (missing) => sess.getProfileService?.()?.getUinByUid?.('FriendsServiceImpl', missing),
      async (missing) => {
        const ret = await getGroupService()?.getUinByUids?.(missing);
        return ret instanceof Map ? ret : ret?.uins;
      },
      async (missing) => (await sess.getUixConvertService?.()?.getUin?.(missing))?.uinInfo,
    ];
    return await convertIds(uids, sources, (uin) => Boolean(uin) && String(uin) !== '0');
  }

  async function uidsFromProfiles(uins) {
    const found = {};
    for (const uin of uins) found[uin] = (await profileByUin(uin))?.uid;
    return found;
  }

  async function rpcUinToUid(uins) {
    const sess = requireSession();
    const sources = [
      (missing) => sess.getProfileService?.()?.getUidByUin?.('FriendsServiceImpl', missing),
      async (missing) => {
        const ret = await getGroupService()?.getUidByUins?.(missing);
        return ret instanceof Map ? ret : ret?.uids;
      },
      async (missing) => (await sess.getUixConvertService?.()?.getUid?.(missing))?.uidInfo,
      uidsFromProfiles,
    ];
    // The host masks some uids with asterisks.
    return await convertIds(uins, sources, (uid) => Boolean(uid) && !String(uid).includes('*'));
  }

  async function renameGroup(groupCode, name) {
    const ret = await callService('group', 'modifyGroupName', groupCode, name, false);
    if (Number(ret?.result) !== RENAME_NEEDS_MEMBER_MODE) return ret;
    return await callService('group', 'modifyGroupName', groupCode, name, true);
  }

  async function dispatchRpc(call) {
    const method = call?.method;
    switch (method) {
      case 'get_login_state':
        return {
          connected: loginState.connected,
          qr_url: loginState.qrUrl,
          scanned: loginState.scanned,
          uin: loginState.uin,
          uid: loginState.uid,
          session_ready: sessionReady,
          last_error: loginState.lastError,
        };
      case 'get_login_list':
        return await getLoginService().getLoginList();
      case 'refresh_qr':
        return await getLoginService().getQRCodePicture();
      case 'quick_login':
        loginState.tried = true;
        return await getLoginService().quickLoginWithUin(String(call.uin ?? ''));
      case 'send_msg':
        return await rpcSendMsg(call);
      case 'recall_msg':
        return await getMsgService().recallMsg(toNtPeer(call.peer), call.msg_ids || []);
      case 'get_multi_msg':
        return await getMsgService().getMultiMsg(
          toNtPeer(call.peer),
          String(call.root_msg_id ?? ''),
          String(call.parent_msg_id ?? ''),
        );
      case 'multi_forward':
        return await rpcMultiForward(call);
      case 'download_rich_media':
        return await rpcDownloadMedia(call);
      case 'uid_to_uin':
        return await rpcUidToUin(call.uids || []);
      case 'uin_to_uid':
        return await rpcUinToUid(call.uins || []);
      case 'get_self_info':
        return await rpcGetSelfInfo();
      case 'get_friends':
        return await rpcGetFriends();
      case 'get_groups':
        return await rpcGetGroups(Boolean(call.force));
      case 'get_group_members':
        return await getGroupService().getAllMemberList(String(call.group_code ?? ''), Boolean(call.force));
      case 'group_admin': {
        const grp = getGroupService();
        const buddy = requireSession().getBuddyService();
        const p = call.params || {};
        switch (call.action) {
          case 'ban':
            return await grp.setMemberShutUp(String(p.group_id), [{ uid: String(p.uid), timeStamp: Number(p.duration_sec || 0) }]);
          case 'kick':
            return await grp.kickMember(String(p.group_id), [String(p.uid)], Boolean(p.reject_add_request), '');
          case 'set_card':
            return await grp.modifyMemberCardName(String(p.group_id), String(p.uid), String(p.card || ''));
          case 'set_name':
            return await renameGroup(String(p.group_id), String(p.group_name || ''));
          case 'approve_group_add':
            return await grp.operateSysNotify(Boolean(p.doubt), groupNotifyOperation(p));
          case 'approve_friend_add':
            return await buddy.approvalFriendRequest({ friendUid: String(p.friend_uid || ''), reqTime: String(p.req_time || ''), accept: Boolean(p.approve) });
          default:
            throw new Error('unsupported group_admin action: ' + String(call.action));
        }
      }
      case 'service_call': {
        const args = Array.isArray(call.args) ? call.args : [];
        const substitute = serviceSubstitutes[`${call.service}.${call.fn_name}`];
        if (substitute) return await substitute(...args);
        return await callService(call.service, call.fn_name, ...args);
      }
      default:
        throw new Error('unimplemented: ' + String(method));
    }
  }

  function handleLine(line, conn) {
    if (!line) return;
    let frame;
    try {
      frame = JSON.parse(line);
    } catch {
      return;
    }
    if (frame.kind !== 'call') return;
    // A restarted engine reuses call ids, so a reply only goes back over the connection that asked.
    const answer = (reply) => {
      if (socket === conn) sendFrame({ kind: 'reply', id: frame.id, reply });
    };
    Promise.resolve()
      .then(() => dispatchRpc(frame.call))
      .then(
        (data) => answer({ status: 'ok', data: data === undefined ? null : data }),
        (err) => answer({ status: err?.unsupported ? 'unsupported' : 'err', message: String(err?.message || err) }),
      );
  }

  function replayCachedState() {
    sendEvent({ event: 'hello', protocol: 1 });
    if (loginState.connected) announceLoginPage();
    if (loginState.qrUrl) sendEvent({ event: 'qr_code', url: loginState.qrUrl });
    if (loginState.scanned) sendEvent({ event: 'qr_scanned' });
    if (loginState.uin && loginState.uid) {
      sendEvent({ event: 'login_ready', uin: loginState.uin, uid: loginState.uid });
    }
    if (presence.linkLost) sendEvent({ event: 'login_disconnected' });
    if (presence.online !== null) sendEvent({ event: 'online_status', online: presence.online });
    if (presence.status !== null) sendEvent({ event: 'self_status', status: presence.status });
    if (sessionReady) sendEvent({ event: 'session_ready' });
  }

  function connect() {
    if (!sockPath) return;
    const conn = net.createConnection({ path: sockPath });
    conn.setEncoding('utf8');
    conn.on('connect', () => {
      socket = conn;
      backoffMs = INITIAL_BACKOFF_MS;
      replayCachedState();
    });
    conn.on('data', (chunk) => {
      const lines = (recvBuf + chunk).split('\n');
      recvBuf = lines.pop();
      for (const line of lines) handleLine(line, conn);
      if (Buffer.byteLength(recvBuf, 'utf8') > MAX_RECV_BUF_BYTES) {
        recvBuf = '';
        conn.destroy();
      }
    });
    conn.on('error', () => {});
    conn.on('close', () => {
      if (socket === conn) {
        socket = null;
        recvBuf = '';
      }
      const delay = backoffMs;
      backoffMs = Math.min(backoffMs * 2, MAX_BACKOFF_MS);
      setTimeout(connect, delay);
    });
  }

  connect();

  const sessClass = realExports.NodeIQQNTWrapperSession;
  const sessClassCache = new Map();
  const sessClassProxy = nativeProxy(
    sessClass,
    (key) => {
      const val = Reflect.get(sessClass, key, sessClass);
      if (typeof val !== 'function' || key === 'constructor') return val;
      if (!sessClassCache.has(key)) {
        sessClassCache.set(key, (...args) => {
          const ret = Reflect.apply(val, sessClass, args);
          return key === 'create' || key === 'getNTWrapperSession' ? captureSession(ret) : ret;
        });
      }
      return sessClassCache.get(key);
    },
    captureSession,
  );

  const loginClass = realExports.NodeIKernelLoginService;
  const loginClassCache = new Map();
  const loginClassProxy = loginClass
    ? nativeProxy(loginClass, (key) => {
        const val = Reflect.get(loginClass, key, loginClass);
        if (typeof val !== 'function' || key === 'constructor') return val;
        if (!loginClassCache.has(key)) {
          loginClassCache.set(key, (...args) => {
            const ret = Reflect.apply(val, loginClass, args);
            return key === 'get' ? captureLoginService(ret) : ret;
          });
        }
        return loginClassCache.get(key);
      })
    : null;

  return nativeProxy(realExports, (key) => {
    if (key === 'NodeIQQNTWrapperSession') return sessClassProxy;
    if (key === 'NodeIKernelLoginService' && loginClassProxy) return loginClassProxy;
    return Reflect.get(realExports, key, realExports);
  });
})
