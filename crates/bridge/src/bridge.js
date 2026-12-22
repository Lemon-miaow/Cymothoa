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
  const MEDIA_WAIT_MS = 30000;
  const GROUP_LIST_WAIT_MS = 5000;
  const MAX_RECV_BUF_BYTES = 4 * 1024 * 1024;
  const PUSH_WAIT_MS = 8000;
  const OCR_WAIT_MS = 10000;
  const PTLOGIN_JUMP = 'https://ssl.ptlogin2.qq.com/jump';
  const MAX_JUMP_HOPS = 5;
  const JUMP_BUDGET_MS = 12000;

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
    qrUrl: null,
    scanned: false,
    uin: null,
    uid: null,
    nick: '',
    lastError: null,
  };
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
  const mediaWaiters = new Map();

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
      // The engine drops the whole session on an oversized line, so only the one reply fails instead.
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

  function wrapListenerObject(listener, hooks) {
    const target = listener && typeof listener === 'object' ? listener : {};
    const methods = new Map();
    const descriptors = Object.getOwnPropertyDescriptors(target);
    const wrapped = {};

    for (const [name, hook] of Object.entries(hooks)) {
      const fn = (...args) => {
        const orig = target[name];
        const ret = typeof orig === 'function' ? Reflect.apply(orig, target, args) : undefined;
        try {
          hook(...args);
        } catch {}
        return ret;
      };
      wrapped[name] = fn;
      descriptors[name] = { value: fn, enumerable: true, configurable: true };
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

  function notifySendWaiters(msg) {
    const peerUid = String(msg?.peerUid ?? '');
    const guildId = String(msg?.guildId ?? '');
    const status = Number(msg?.sendStatus ?? -1);
    const fromSelf = !loginState.uid || String(msg?.senderUid ?? '') === loginState.uid;
    if (status === 2 && fromSelf && isMultiForwardArk(msg)) {
      for (let i = 0; i < forwardWaiters.length; i++) {
        const fw = forwardWaiters[i];
        if (fw.peerUid !== peerUid) continue;
        removeWaiter(forwardWaiters, fw);
        fw.resolve({ msgId: String(msg.msgId ?? ''), sendStatus: status, raw: msg });
        break;
      }
    }
    if (status !== 2 && status !== 0) return;
    for (let i = 0; i < sendWaiters.length; i++) {
      const w = sendWaiters[i];
      const matched = w.uniqueId ? guildId === w.uniqueId : fromSelf && w.peerUid === peerUid;
      if (!matched) continue;
      removeWaiter(sendWaiters, w);
      if (status === 2) {
        w.resolve({ msgId: String(msg.msgId ?? ''), sendStatus: status, raw: msg });
      } else {
        w.reject(new Error(`send failed with sendStatus=${status}`));
      }
      return;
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

  function notifyMediaWaiter(info) {
    const key = `${info?.msgId ?? ''}:${info?.msgElementId ?? info?.elementId ?? ''}`;
    const list = mediaWaiters.get(key);
    if (!list || list.length === 0) return;
    mediaWaiters.delete(key);
    for (const waiter of list) {
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.resolve(info);
    }
  }

  function wrapMsgListener(listener) {
    return wrapListenerObject(listener, {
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
        notifyMediaWaiter(info);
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
      onKickedOffLine: (info) => {
        sessionReady = false;
        loginState.uin = null;
        loginState.uid = null;
        const tips = String(info?.tipsDesc || info?.tipsTitle || 'kicked offline');
        sendEvent({ event: 'kicked_offline', tips });
      },
    });
  }

  function wrapGroupListener(listener) {
    return wrapListenerObject(listener, {
      onGroupListUpdate: (_updateType, groupList) => {
        if (!Array.isArray(groupList)) return;
        cachedGroups = groupList;
        groupListSeen = true;
        while (groupListWaiters.length > 0) {
          const w = groupListWaiters.shift();
          if (w.timer) clearTimeout(w.timer);
          w.resolve(groupList);
        }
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
        resolveMatchingWaiter(sysNotifyWaiters, () => true, payload);
        sendEvent({ event: 'group_notify', raw: payload });
      },
      onGroupSingleScreenNotifiesV2: (doubt, seq, ...rest) => {
        const payload = { doubt: Boolean(doubt), seq: String(seq ?? ''), notifies: rest.find(Array.isArray) || [] };
        resolveMatchingWaiter(sysNotifyWaiters, () => true, payload);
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
      entry = { ...meta, resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeWaiter(list, entry);
        onTimeout(resolve, reject);
      }, timeoutMs);
      list.push(entry);
    });
    promise.catch(() => {});
    return { entry, promise };
  }

  function wrapProfileListener(listener) {
    return wrapListenerObject(listener, {
      onUserDetailInfoChanged: (info) => {
        if (!info) return;
        resolveMatchingWaiter(userDetailWaiters, (w) => String(info.uid ?? '') === w.uid, info);
      },
      onProfileDetailInfoChanged: (info) => {
        if (!info) return;
        resolveMatchingWaiter(userDetailWaiters, (w) => String(info.uid ?? '') === w.uid, info);
      },
    });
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

  function wrapLoginListener(listener) {
    return wrapListenerObject(listener, {
      onLoginConnected: () => {
        loginState.connected = true;
        sendEvent({ event: 'login_connected' });
      },
      onQRCodeGetPicture: (info) => {
        const url = info?.qrcodeUrl || info?.qrCodeUrl || '';
        if (url) {
          loginState.qrUrl = String(url);
          loginState.scanned = false;
          sendEvent({ event: 'qr_code', url: loginState.qrUrl });
        }
      },
      onQRCodeSessionUserScaned: () => {
        loginState.scanned = true;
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
    });
  }

  function recordLoginSuccess(info) {
    const uin = String(info?.uin ?? info?.selfUin ?? '');
    const uid = String(info?.uid ?? info?.selfUid ?? '');
    const nick = String(info?.nick ?? info?.nickName ?? '');
    if (nick) loginState.nick = nick;
    if (!uin && !uid) return;
    loginState.uin = uin || loginState.uin;
    loginState.uid = uid || loginState.uid;
    loginState.lastError = null;
    if (loginState.uin && loginState.uid) {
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

    let entry;
    const waitMs = Number(call.wait_ms) > 0 ? Number(call.wait_ms) : SEND_WAIT_MS;
    const waitPromise = new Promise((resolve, reject) => {
      entry = { peerUid: ntPeer.peerUid, uniqueId, resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeWaiter(sendWaiters, entry);
        reject(new Error('sendMsg confirmation timed out'));
      }, waitMs);
      sendWaiters.push(entry);
    });
    waitPromise.catch(() => {});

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
    const svc = getMsgService();
    const srcPeer = toNtPeer(call.src);
    const dstPeer = toNtPeer(call.dst);
    const infos = (call.msg_ids || []).map((id) => ({
      msgId: String(id),
      senderShowName: loginState.nick || '',
    }));

    let entry;
    const waitPromise = new Promise((resolve, reject) => {
      entry = { peerUid: dstPeer.peerUid, resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeWaiter(forwardWaiters, entry);
        reject(new Error('multiForward confirmation timed out'));
      }, SEND_WAIT_MS);
      forwardWaiters.push(entry);
    });
    waitPromise.catch(() => {});

    try {
      const ret = await svc.multiForwardMsgWithComment(infos, srcPeer, dstPeer, [], new Map());
      if (ret && typeof ret.result === 'number' && ret.result !== 0) {
        throw new Error(`multiForward failed: ${ret.errMsg || ret.result}`);
      }
      return await waitPromise;
    } finally {
      removeWaiter(forwardWaiters, entry);
    }
  }

  async function rpcDownloadMedia(call) {
    const params = call.params || {};
    const key = `${params.msgId ?? ''}:${params.elementId ?? ''}`;
    let entry;
    const waitPromise = new Promise((resolve, reject) => {
      entry = { resolve, reject, timer: null };
      entry.timer = setTimeout(() => {
        removeMediaWaiter(key, entry);
        reject(new Error('rich media download timed out'));
      }, MEDIA_WAIT_MS);
      const list = mediaWaiters.get(key) || [];
      list.push(entry);
      mediaWaiters.set(key, list);
    });
    waitPromise.catch(() => {});
    try {
      await getMsgService().downloadRichMedia(params);
      return await waitPromise;
    } finally {
      removeMediaWaiter(key, entry);
    }
  }

  async function rpcGetFriends() {
    const sess = requireSession();
    const buddy = sess.getBuddyService();
    let listRes;
    if (typeof buddy.getBuddyListV2 === 'function') {
      try {
        listRes = await buddy.getBuddyListV2('0', true, 0);
      } catch {
        listRes = await buddy.getBuddyListV2('0', 0);
      }
      const cats = Array.isArray(listRes?.data) ? listRes.data : [];
      const uids = cats.flatMap((c) => (Array.isArray(c?.buddyUids) ? c.buddyUids : []));
      if (uids.length === 0) return [];
      const prof = sess.getProfileService();
      const infoMap = await prof.getCoreAndBaseInfo('nodeStore', uids);
      const items = infoMap instanceof Map ? Array.from(infoMap.values()) : Object.values(infoMap || {});
      return items.map((v) => ({
        uin: String(v?.uin ?? ''),
        uid: String(v?.uid ?? ''),
        nick: String(v?.coreInfo?.nick ?? v?.nick ?? ''),
        remark: String(v?.coreInfo?.remark ?? v?.remark ?? ''),
      }));
    }
    return await buddy.getBuddyList(false);
  }

  async function rpcGetGroups() {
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
      const ret = await grp.getGroupList(false);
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

  async function rpcGetSelfInfo() {
    if (!loginState.nick && loginState.uid && session) {
      try {
        const infoMap = await session.getProfileService().getCoreAndBaseInfo('nodeStore', [loginState.uid]);
        const item = infoMap instanceof Map ? infoMap.get(loginState.uid) : infoMap?.[loginState.uid];
        const nick = item?.coreInfo?.nick ?? item?.nick ?? '';
        if (nick) loginState.nick = String(nick);
      } catch {}
    }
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
    const tipOff = requireSession().getTipOffService?.();
    if (!tipOff || typeof tipOff.getPskey !== 'function') throw new Error('tip_off.getPskey unavailable');
    const res = await tipOff.getPskey(list, true);
    if (typeof res?.result === 'number' && res.result !== 0) {
      throw new Error(`getPskey failed: ${res.result} ${res.errMsg || ''}`);
    }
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
    const key = await requireSession().getTicketService().forceFetchClientKey('');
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
    const sess = requireSession();
    const buddy = sess.getBuddyService();
    const listRes = await buddy.getBuddyListV2('0', true, 0);
    const cats = Array.isArray(listRes?.data) ? listRes.data : [];
    const allUids = cats.flatMap((c) => (Array.isArray(c?.buddyUids) ? c.buddyUids : []));
    const infoMap = new Map();
    if (allUids.length > 0) {
      const raw = await sess.getProfileService().getCoreAndBaseInfo('nodeStore', allUids);
      for (const [k, v] of mapToEntries(raw)) infoMap.set(String(k), v);
    }
    return cats.map((c) => ({
      categoryId: Number(c?.categoryId ?? 0),
      categoryName: String(c?.categroyName ?? c?.categoryName ?? ''),
      categoryMbCount: Number(c?.categroyMbCount ?? c?.categoryMbCount ?? (c?.buddyUids?.length || 0)),
      buddyList: (Array.isArray(c?.buddyUids) ? c.buddyUids : []).map((uid) => {
        const info = infoMap.get(String(uid)) || {};
        return {
          uin: String(info?.uin ?? ''),
          uid: String(uid),
          nick: String(info?.coreInfo?.nick ?? info?.nick ?? ''),
          remark: String(info?.coreInfo?.remark ?? info?.remark ?? ''),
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
      const ret = await prof.getUserDetailInfo(String(uid));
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
    const grp = getGroupService();
    if (cachedGroups.length === 0) {
      try { await rpcGetGroups(); } catch {}
    }
    const summary = cachedGroups.find((g) => String(g?.groupCode ?? '') === code) || null;
    const { entry, promise } = addTimedWaiter(groupDetailWaiters, { groupCode: code }, 2500, (res) => res(null));
    try {
      const ret = await grp.getGroupDetailInfo(code, 0);
      const detail = ret && ret.groupCode ? ret : await promise;
      return { summary, detail };
    } finally {
      removeWaiter(groupDetailWaiters, entry);
    }
  }

  async function helperGetGroupShutList(groupCode) {
    const code = String(groupCode);
    const grp = getGroupService();
    const all = await grp.getAllMemberList(code, false);
    const infos = all?.result?.infos;
    const nowSec = Math.floor(Date.now() / 1000);
    return mapToEntries(infos)
      .map(([, m]) => m)
      .filter((m) => Number(m?.shutUpTime ?? 0) > nowSec);
  }

  function pushTimeout(what, waitMs) {
    return (_res, reject) => reject(new Error(`${what} did not arrive from the host within ${waitMs} ms`));
  }

  async function helperGetSystemMsg() {
    const grp = getGroupService();
    const { entry, promise } = addTimedWaiter(sysNotifyWaiters, {}, PUSH_WAIT_MS, pushTimeout('group system messages', PUSH_WAIT_MS));
    try {
      const ret = await grp.getSingleScreenNotifies(false, '0', 20);
      if (Array.isArray(ret?.notifies)) return ret;
      if (typeof ret?.result === 'number' && ret.result !== 0) {
        throw new Error(`getSingleScreenNotifies failed: ${ret.result} ${ret.errMsg || ''}`);
      }
      return await promise;
    } finally {
      removeWaiter(sysNotifyWaiters, entry);
    }
  }

  async function helperGetGroupBulletins(groupCode) {
    const code = String(groupCode);
    const grp = getGroupService();
    const pskey = await fetchPskeyValue('qun.qq.com');
    const { entry, promise } = addTimedWaiter(bulletinWaiters, { groupCode: code }, PUSH_WAIT_MS, pushTimeout('group notices', PUSH_WAIT_MS));
    try {
      await grp.getGroupBulletinList(code, pskey, '', {
        startIndex: -1,
        num: 20,
        needInstructionsForJoinGroup: 0,
        needPublisherInfo: 1,
      });
      return await promise;
    } finally {
      removeWaiter(bulletinWaiters, entry);
    }
  }

  async function helperPublishGroupBulletin(groupCode, content, imagePath, pinned, confirmRequired) {
    const code = String(groupCode);
    const grp = getGroupService();
    const pskey = await fetchPskeyValue('qun.qq.com');
    let picInfo = undefined;
    if (imagePath) {
      const up = await grp.uploadGroupBulletinPic(code, pskey, String(imagePath));
      if (up?.picInfo) picInfo = up.picInfo;
    }
    return await grp.publishGroupBulletin(code, pskey, {
      text: String(content ?? ''),
      picInfo,
      oldFeedsId: '',
      pinned: Number(pinned ?? 0),
      confirmRequired: Number(confirmRequired ?? 1),
    });
  }

  async function helperDeleteGroupBulletin(groupCode, noticeId) {
    const code = String(groupCode);
    const grp = getGroupService();
    const pskey = await fetchPskeyValue('qun.qq.com');
    return await grp.deleteGroupBulletin(code, pskey, String(noticeId ?? ''));
  }

  async function helperGetGroupFsInfo(groupCode) {
    const code = String(groupCode);
    const rm = requireSession().getRichMediaService();
    const space = await rm.getGroupSpace(code);
    const cnt = await rm.batchGetGroupFileCount([code]);
    const fileCount = Number(cnt?.groupFileCounts?.[0] ?? 0);
    return { space, fileCount };
  }

  async function helperGetGroupFileList(groupCode, req) {
    const code = String(groupCode);
    const rm = requireSession().getRichMediaService();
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
      const reqId = await rm.getGroupFileList(code, form);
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
    const rm = requireSession().getRichMediaService();
    const { entry, promise } = addTimedWaiter(ocrWaiters, {}, OCR_WAIT_MS, pushTimeout('OCR result', OCR_WAIT_MS));
    try {
      const ret = await rm.getScreenOCR(String(imagePath));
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
      const ret = await getMsgService().getOnLineDev();
      if (typeof ret?.result === 'number' && ret.result !== 0) {
        throw new Error(`getOnLineDev failed: ${ret.result} ${ret.errMsg || ''}`);
      }
      return { result: 0, onLineDev: await promise };
    } finally {
      removeWaiter(onlineDevWaiters, entry);
    }
  }

  function unsupported(what, reason) {
    const e = new Error(`${what} is not supported by the desktop host: ${reason}`);
    e.unsupported = true;
    return e;
  }

  async function ownMiniProfile(prof, nick, longNick) {
    const uid = String(loginState.uid || '');
    const raw = uid ? await prof.getCoreAndBaseInfo('nodeStore', [uid]) : null;
    const base = (raw instanceof Map ? raw.get(uid) : raw?.[uid])?.baseInfo;
    if (!base) throw new Error('own profile not available from the host');
    return {
      nick,
      longNick: longNick || String(base.longNick ?? ''),
      sex: Number(base.sex ?? 0),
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
    const prof = profileService || requireSession().getProfileService();
    if (nick) return await prof.modifyDesktopMiniProfile(await ownMiniProfile(prof, nick, longNick));
    if (longNick) return await prof.setLongNick(longNick);
    return { result: 0 };
  }

  async function helperForwardSingle(msgId, srcPeer, dstPeer) {
    return await getMsgService().forwardMsg([String(msgId)], srcPeer, [dstPeer], new Map());
  }

  async function helperSendPoke(groupId, targetUin, targetUid) {
    const svc = getMsgService();
    const peer = groupId
      ? { chatType: 2, peerUid: String(groupId), guildId: '' }
      : { chatType: 1, peerUid: String(targetUid || targetUin), guildId: '' };
    return await svc.sendNudge(peer, String(targetUin), String(groupId || targetUin));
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
    ocrImage: helperOcrImage,
    forwardSingle: helperForwardSingle,
    sendPoke: helperSendPoke,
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

  async function rpcUidToUin(uids) {
    const sess = requireSession();
    const out = {};
    const prof = sess.getProfileService?.();
    if (prof?.getUinByUid) {
      const map = await prof.getUinByUid('FriendsServiceImpl', uids);
      if (map instanceof Map) {
        for (const [k, v] of map.entries()) if (v) out[String(k)] = String(v);
      } else if (map && typeof map === 'object') {
        for (const [k, v] of Object.entries(map)) if (v) out[String(k)] = String(v);
      }
    }
    const missing = uids.filter((u) => !out[u]);
    const grp = getGroupService();
    if (missing.length > 0 && grp?.getUinByUids) {
      const ret = await grp.getUinByUids(missing);
      for (const [k, v] of mapToEntries(ret instanceof Map ? ret : ret?.uins)) if (v) out[String(k)] = String(v);
    }
    return out;
  }

  async function rpcUinToUid(uins) {
    const sess = requireSession();
    const out = {};
    const prof = sess.getProfileService?.();
    if (prof?.getUidByUin) {
      const map = await prof.getUidByUin('FriendsServiceImpl', uins);
      if (map instanceof Map) {
        for (const [k, v] of map.entries()) if (v) out[String(k)] = String(v);
      } else if (map && typeof map === 'object') {
        for (const [k, v] of Object.entries(map)) if (v) out[String(k)] = String(v);
      }
    }
    const missing = uins.filter((u) => !out[u]);
    const grp = getGroupService();
    if (missing.length > 0 && grp?.getUidByUins) {
      const ret = await grp.getUidByUins(missing);
      for (const [k, v] of mapToEntries(ret instanceof Map ? ret : ret?.uids)) if (v) out[String(k)] = String(v);
    }
    return out;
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
        return await rpcGetGroups();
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
            return await grp.modifyGroupName(String(p.group_id), String(p.group_name || ''), false);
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
        const sess = requireSession();
        const svcMap = {
          helper: () => helperService,
          msg: () => getMsgService(),
          group: () => getGroupService(),
          buddy: () => sess.getBuddyService?.(),
          profile: () => profileService || sess.getProfileService?.(),
          profile_like: () => sess.getProfileLikeService?.(),
          rich_media: () => sess.getRichMediaService?.(),
          ticket: () => sess.getTicketService?.(),
          tip_off: () => sess.getTipOffService?.(),
          online_status: () => sess.getOnlineStatusService?.(),
          file_bridge: () => sess.getFileBridgeHostService?.(),
        };
        const getter = svcMap[call.service];
        const svc = getter ? getter() : null;
        if (!svc || typeof svc[call.fn_name] !== 'function') {
          throw new Error(`host method unavailable: ${call.service}.${call.fn_name}`);
        }
        return await svc[call.fn_name](...args);
      }
      default:
        throw new Error('unimplemented: ' + String(method));
    }
  }

  function handleLine(line) {
    if (!line) return;
    let frame;
    try {
      frame = JSON.parse(line);
    } catch {
      return;
    }
    if (frame.kind !== 'call') return;
    Promise.resolve()
      .then(() => dispatchRpc(frame.call))
      .then(
        (data) => {
          sendFrame({
            kind: 'reply',
            id: frame.id,
            reply: { status: 'ok', data: data === undefined ? null : data },
          });
        },
        (err) => {
          sendFrame({
            kind: 'reply',
            id: frame.id,
            reply: err?.unsupported
              ? { status: 'unsupported', message: String(err.message) }
              : { status: 'err', message: String(err?.message || err) },
          });
        },
      );
  }

  function replayCachedState() {
    sendEvent({ event: 'hello', protocol: 1 });
    if (loginState.connected) sendEvent({ event: 'login_connected' });
    if (loginState.qrUrl) sendEvent({ event: 'qr_code', url: loginState.qrUrl });
    if (loginState.scanned) sendEvent({ event: 'qr_scanned' });
    if (loginState.uin && loginState.uid) {
      sendEvent({ event: 'login_ready', uin: loginState.uin, uid: loginState.uid });
    }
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
      recvBuf += chunk;
      if (Buffer.byteLength(recvBuf, 'utf8') > MAX_RECV_BUF_BYTES) {
        recvBuf = '';
        conn.destroy();
        return;
      }
      let idx;
      while ((idx = recvBuf.indexOf('\n')) >= 0) {
        const line = recvBuf.slice(0, idx);
        recvBuf = recvBuf.slice(idx + 1);
        handleLine(line);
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
