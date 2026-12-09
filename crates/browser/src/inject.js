(() => {
  const KEY = '__wsi';
  if (Object.prototype.hasOwnProperty.call(window, KEY)) return;
  const NativeWebSocket = window.WebSocket;
  if (typeof NativeWebSocket !== 'function') return;

  const nativeSend = NativeWebSocket.prototype.send;
  const nativeAddListener = EventTarget.prototype.addEventListener;
  const nativeDispatch = EventTarget.prototype.dispatchEvent;
  const binding = window.__BINDING__;
  const replayed = new WeakSet();
  let rules = [];

  function report(message) {
    const fn = typeof binding === 'function' ? binding : window.__BINDING__;
    if (typeof fn !== 'function') return;
    try { fn(JSON.stringify(message)); } catch (_) { /* the page removed the binding */ }
  }

  function compile(list) {
    const compiled = [];
    for (const rule of Array.isArray(list) ? list : []) {
      if (!rule || !rule.enabled) continue;
      const pattern = rule.pattern && rule.pattern.value ? rule.pattern : null;
      let regex = null;
      if (pattern && pattern.kind === 'regex') {
        try {
          regex = new RegExp(pattern.value);
        } catch (err) {
          report({ kind: 'rule_error', rule: rule.id, message: String(err) });
          continue;
        }
      }
      compiled.push({ ...rule, pattern, regex });
    }
    return compiled;
  }

  function matches(rule, url, dir, data) {
    if (rule.direction && rule.direction !== dir) return false;
    if (rule.url_contains && !String(url).includes(rule.url_contains)) return false;
    if (!rule.pattern) return true;
    if (typeof data !== 'string') return false;
    return rule.regex ? rule.regex.test(data) : data.includes(rule.pattern.value);
  }

  function pick(url, dir, data) {
    for (const rule of rules) {
      if (matches(rule, url, dir, data) && Math.random() < rule.probability) return rule;
    }
    return null;
  }

  function sizeOf(data) {
    if (typeof data === 'string') return data.length;
    if (data instanceof Blob) return data.size;
    return data && typeof data.byteLength === 'number' ? data.byteLength : 0;
  }

  function rewrite(rule, data) {
    if (typeof data !== 'string') return data;
    const replacement = rule.action.with;
    if (!rule.pattern) return replacement;
    if (rule.regex) return data.replace(new RegExp(rule.regex.source, 'g'), replacement);
    return data.split(rule.pattern.value).join(replacement);
  }

  function note(rule, dir, url, data) {
    const action = rule.action.type === 'delay' ? `delay ${rule.action.ms}ms` : rule.action.type;
    report({
      kind: 'fault', rule: rule.id, action, dir, url: String(url), size: sizeOf(data),
      preview: typeof data === 'string' ? data.slice(0, 200) : `[binary ${sizeOf(data)} B]`,
    });
  }

  NativeWebSocket.prototype.send = function send(data) {
    const rule = rules.length ? pick(this.url, 'up', data) : null;
    if (!rule) return nativeSend.call(this, data);
    note(rule, 'up', this.url, data);
    switch (rule.action.type) {
      case 'drop':
        return undefined;
      case 'delay': {
        const socket = this;
        setTimeout(() => {
          try { nativeSend.call(socket, data); } catch (_) { /* closed while delayed */ }
        }, rule.action.ms);
        return undefined;
      }
      case 'duplicate':
        nativeSend.call(this, data);
        return nativeSend.call(this, data);
      case 'replace':
        return nativeSend.call(this, rewrite(rule, data));
      default:
        return nativeSend.call(this, data);
    }
  };

  // Registered in the constructor, so it runs before any listener or onmessage the page adds.
  function intercept(event) {
    if (replayed.has(event) || !rules.length) return;
    const socket = event.currentTarget;
    const rule = pick(socket.url, 'down', event.data);
    if (!rule) return;
    event.stopImmediatePropagation();
    note(rule, 'down', socket.url, event.data);
    const deliver = (data) => {
      const copy = new MessageEvent('message', { data, origin: event.origin, lastEventId: event.lastEventId });
      replayed.add(copy);
      nativeDispatch.call(socket, copy);
    };
    switch (rule.action.type) {
      case 'drop':
        return;
      case 'delay':
        setTimeout(() => deliver(event.data), rule.action.ms);
        return;
      case 'duplicate':
        deliver(event.data);
        deliver(event.data);
        return;
      case 'replace':
        deliver(rewrite(rule, event.data));
        return;
      default:
        deliver(event.data);
    }
  }

  window.WebSocket = new Proxy(NativeWebSocket, {
    construct(target, args, newTarget) {
      const socket = Reflect.construct(target, args, newTarget);
      nativeAddListener.call(socket, 'message', intercept);
      return socket;
    },
  });

  Object.defineProperty(window, KEY, {
    value: Object.freeze({ setRules(list) { rules = compile(list); } }),
    enumerable: false,
  });
  rules = compile(__RULES__);
})();
