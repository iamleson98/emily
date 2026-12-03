//! The script that runs inside the page, in an isolated world (its own JavaScript globals, so
//! the page cannot see or change it; it shares the DOM).
//!
//! It is a constant: nothing from the page or from the model is ever pasted into it. Calls pass
//! plain JSON values (numbers and the fingerprint string) through [`call`].
//!
//! `snapshot(gen)` numbers the actionable elements; every other function takes that number, the
//! generation it came from and the fingerprint (role and name) the snapshot showed, and answers
//! `{error: 'stale'}` when the page is no longer what was listed.

/// The library. An expression that defines `globalThis.__emily` once per page and returns it.
pub(super) const LIB: &str = r#"(function () {
const G = globalThis;
if (G.__emily && G.__emily.v === 1) { return G.__emily; }
const E = { v: 1, gen: 0, els: new Map(), meta: new Map() };
const CAP = 200;
const norm = (s) => (s == null ? '' : String(s)).replace(/\s+/g, ' ').trim();
const cut = (s, n) => { s = norm(s); return s.length > n ? s.slice(0, n - 1) + '…' : s; };
const low = (s) => norm(s).toLowerCase();
const winOf = (el) => el.ownerDocument.defaultView || window;
const textOf = (el) => norm(String((el.innerText !== undefined ? el.innerText : el.textContent) || '').slice(0, 400));
const CAPTCHA_RE = /recaptcha|hcaptcha|turnstile|captcha|arkose|funcaptcha|geetest/i;

function isCaptchaFrame(el) {
  if (el.tagName !== 'IFRAME') { return false; }
  return CAPTCHA_RE.test(String(el.src || '') + ' ' + String(el.title || '') + ' ' + String(el.getAttribute('name') || ''));
}
function isCaptchaBox(el) {
  if (el.tagName === 'IFRAME') { return false; }
  const c = (typeof el.className === 'string' ? el.className : '') + ' ' + (el.id || '');
  return /(^|[\s_-])(g-recaptcha|h-captcha|cf-turnstile|captcha)([\s_-]|$)/i.test(c) || el.hasAttribute('data-sitekey');
}
function inCaptcha(el) {
  try { return !!el.closest('.g-recaptcha,.h-captcha,.cf-turnstile,[data-sitekey]'); } catch (e) { return false; }
}
function visible(el) {
  let cs;
  try { cs = winOf(el).getComputedStyle(el); } catch (e) { return false; }
  if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') { return false; }
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}
function offsetOf(el) {
  let x = 0, y = 0, n = 0;
  let w = winOf(el);
  try {
    while (w && w.frameElement && n++ < 6) {
      const r = w.frameElement.getBoundingClientRect();
      x += r.left; y += r.top;
      w = w.parent;
    }
  } catch (e) { }
  return { x: x, y: y };
}
function inView(el) {
  const r = el.getBoundingClientRect();
  const o = offsetOf(el);
  const top = r.top + o.y, left = r.left + o.x;
  return top < window.innerHeight && top + r.height > 0 && left < window.innerWidth && left + r.width > 0;
}
function collect(root, out, depth) {
  let all;
  try { all = root.querySelectorAll('*'); } catch (e) { return; }
  for (const el of all) {
    out.push(el);
    if (out.length > 30000) { return; }
    if (el.shadowRoot && depth < 5) { collect(el.shadowRoot, out, depth + 1); }
    const t = el.tagName;
    if ((t === 'IFRAME' || t === 'FRAME') && depth < 4) {
      let d = null;
      try { d = el.contentDocument; } catch (e) { }
      if (d && d.documentElement) { collect(d, out, depth + 1); }
    }
  }
}
function mapRole(r) {
  if (['button', 'menuitem', 'tab', 'option', 'switch', 'menuitemcheckbox', 'menuitemradio'].includes(r)) { return 'button'; }
  if (r === 'link') { return 'link'; }
  if (r === 'checkbox') { return 'checkbox'; }
  if (r === 'radio') { return 'radio'; }
  if (r === 'textbox' || r === 'searchbox' || r === 'combobox') { return 'textbox'; }
  return null;
}
function roleOf(el) {
  const tag = el.tagName.toLowerCase();
  const ar = low(el.getAttribute('role'));
  if (tag === 'a') {
    // An explicit role comes first: <a role="button"> is a button, whatever its href.
    const mr = ar ? mapRole(ar) : null;
    if (mr) { return mr; }
    const href = el.getAttribute('href');
    if (href === null) { return null; }
    // A link inside the same page does not go anywhere: it acts like a button.
    return href.trim().charAt(0) === '#' ? 'button' : 'link';
  }
  if (tag === 'button' || tag === 'summary') { return 'button'; }
  if (tag === 'input') {
    const t = low(el.type || el.getAttribute('type') || 'text');
    if (t === 'hidden' || t === 'range' || t === 'color') { return null; }
    if (['submit', 'button', 'reset', 'image'].includes(t)) { return 'button'; }
    if (t === 'checkbox') { return 'checkbox'; }
    if (t === 'radio') { return 'radio'; }
    if (t === 'password') { return 'password'; }
    if (t === 'file') { return 'file'; }
    return 'textbox';
  }
  if (tag === 'textarea') { return 'textbox'; }
  if (tag === 'select') { return 'select'; }
  const ce = el.getAttribute('contenteditable');
  if (ce !== null && ce.toLowerCase() !== 'false') { return 'textbox'; }
  return ar ? mapRole(ar) : null;
}
const FIELD_ROLES = ['textbox', 'password', 'checkbox', 'radio', 'select', 'file'];
function labelsText(el) {
  try { if (el.labels && el.labels.length) { return Array.from(el.labels).map(textOf).join(' '); } } catch (e) { }
  return '';
}
function nameOf(el, role) {
  const doc = el.ownerDocument;
  const tag = el.tagName.toLowerCase();
  const isField = FIELD_ROLES.includes(role);
  let n = norm(el.getAttribute('aria-label'));
  if (!n) {
    const ids = el.getAttribute('aria-labelledby');
    if (ids) { n = norm(ids.split(/\s+/).map((i) => { const t = doc.getElementById(i); return t ? textOf(t) : ''; }).join(' ')); }
  }
  if (!n && isField) { n = norm(labelsText(el)); }
  if (!n && tag === 'input' && ['submit', 'button', 'reset'].includes(low(el.type))) { n = norm(el.value); }
  if (!n && tag === 'input' && low(el.type) === 'image') { n = norm(el.alt); }
  if (!n && !isField && tag !== 'iframe') { n = textOf(el); }
  if (!n && !isField && tag !== 'iframe') {
    const img = el.querySelector('img[alt]');
    if (img) { n = norm(img.alt); }
  }
  if (!n && !isField && tag !== 'iframe') {
    const svg = el.querySelector('svg title');
    if (svg) { n = norm(svg.textContent); }
  }
  if (!n && (role === 'checkbox' || role === 'radio') && el.parentElement) { n = textOf(el.parentElement); }
  if (!n) { n = norm(el.getAttribute('placeholder')); }
  if (!n) { n = norm(el.getAttribute('title')); }
  if (!n && isField) { n = norm(el.getAttribute('name') || ''); }
  return cut(n, 80);
}
function formOf(el) {
  try { const f = el.form; if (f && f.tagName === 'FORM') { return f; } } catch (e) { }
  return el.closest ? el.closest('form') : null;
}
function isSubmit(el) {
  const tag = el.tagName.toLowerCase();
  let t = '';
  if (tag === 'button') { t = low(el.getAttribute('type') || 'submit'); }
  else if (tag === 'input') { t = low(el.type); }
  else { return false; }
  return (t === 'submit' || t === 'image') && !!formOf(el);
}
function controlsOf(form) {
  const list = Array.from(form.querySelectorAll('input,select,textarea,button'));
  if (form.id) {
    try {
      for (const c of form.ownerDocument.querySelectorAll('[form="' + CSS.escape(form.id) + '"]')) {
        if (!list.includes(c)) { list.push(c); }
      }
    } catch (e) { }
  }
  return list;
}
function defaultSubmitter(form) {
  for (const c of controlsOf(form)) { if (isSubmit(c) && formOf(c) === form) { return c; } }
  return null;
}
function rawValue(el, role) {
  if (role === 'password' || role === 'file') { return ''; }
  if (role === 'checkbox' || role === 'radio') { return el.checked || el.getAttribute('aria-checked') === 'true' ? 'yes' : ''; }
  if (role === 'select') {
    try { const o = el.selectedOptions && el.selectedOptions[0]; return o ? norm(o.textContent) : ''; } catch (e) { return ''; }
  }
  if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') { return String(el.value); }
  return norm(el.textContent);
}
function fieldValue(el, role, max) { return cut(rawValue(el, role), max); }
function hashOf(s) {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 0x01000193) >>> 0; }
  return s.length + ':' + h.toString(16);
}
function fieldType(el, role) {
  if (role === 'password') { return 'password'; }
  if (el.tagName === 'INPUT') { return low(el.type); }
  return role === 'textbox' ? 'text' : role;
}
function actionHost(form, sub) {
  let a = form.getAttribute('action');
  const fa = sub && sub.getAttribute('formaction');
  if (fa) { a = fa; }
  try {
    const u = new URL(a || '', form.ownerDocument.baseURI);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') { return '(script)'; }
    return u.host;
  } catch (e) { return ''; }
}
function formFacts(form) {
  const sub = defaultSubmitter(form);
  let method = low(form.getAttribute('method') || 'get');
  const fm = sub && sub.getAttribute('formmethod');
  if (fm) { method = low(fm); }
  const fields = [];
  let hidden = 0;
  for (const c of controlsOf(form)) {
    const tag = c.tagName.toLowerCase();
    if (tag === 'input' && low(c.type) === 'hidden') { hidden++; continue; }
    const role = roleOf(c);
    if (!role || role === 'button') { continue; }
    if (!visible(c)) { continue; }
    fields.push({ label: cut(nameOf(c, role), 40), type: fieldType(c, role), value: fieldValue(c, role, 40), vh: hashOf(rawValue(c, role)) });
  }
  let captcha = false;
  try { captcha = !!form.querySelector('.g-recaptcha,.h-captcha,.cf-turnstile,[data-sitekey]') || Array.from(form.querySelectorAll('iframe')).some(isCaptchaFrame); } catch (e) { }
  return {
    method: method === 'get' ? 'get' : 'post',
    host: actionHost(form, sub),
    fields: fields,
    hidden: hidden,
    submitter: sub ? cut(nameOf(sub, 'button'), 40) : '',
    captcha: captcha
  };
}
function describe(el, role, captcha) {
  const tag = el.tagName.toLowerCase();
  const name = role === 'frame' ? '' : nameOf(el, role);
  let disabled = el.getAttribute('aria-disabled') === 'true';
  try { disabled = disabled || el.matches(':disabled'); } catch (e) { }
  const d = {
    role: role, name: name, tag: tag,
    type: tag === 'input' ? low(el.type) : '',
    ac: low(el.getAttribute('autocomplete')),
    ar: low(el.getAttribute('role')),
    nm: cut(el.getAttribute('name') || el.id || '', 40),
    value: '', href: null, download: false,
    disabled: disabled,
    required: !!el.required || el.getAttribute('aria-required') === 'true',
    readonly: !!el.readOnly,
    checked: null, submit: false, captcha: captcha || inCaptcha(el), form: null, inView: false,
    fp: role + '|' + low(name)
  };
  if (role === 'textbox' || role === 'select') { d.value = fieldValue(el, role, 200); }
  if (role === 'checkbox' || role === 'radio') { d.checked = !!el.checked || el.getAttribute('aria-checked') === 'true'; }
  if (role === 'link') {
    const raw = typeof el.href === 'string' ? el.href : String(el.getAttribute('href') || '');
    d.href = raw;
    d.download = el.hasAttribute('download') || /\.(zip|dmg|exe|pkg|iso|msi)([?#]|$)/i.test(raw);
  }
  if (role === 'button') { d.submit = isSubmit(el); }
  return d;
}
function get(id, gen, fp) {
  if (E.gen !== gen) { return { error: 'stale' }; }
  const el = E.els.get(id);
  const m = E.meta.get(id);
  if (!el || !m || !el.isConnected) { return { error: 'stale' }; }
  const now = m.role + '|' + low(m.role === 'frame' ? '' : nameOf(el, m.role));
  if (now !== fp) { return { error: 'stale' }; }
  return { el: el, role: m.role, captcha: m.captcha };
}
E.snapshot = function (gen) {
  E.gen = gen;
  E.els = new Map();
  E.meta = new Map();
  const all = [];
  collect(document, all, 0);
  const items = [];
  for (const el of all) {
    let role = null, captcha = false;
    if (isCaptchaFrame(el) || (isCaptchaBox(el) && !el.querySelector('iframe'))) {
      role = 'frame'; captcha = true;
    } else {
      role = roleOf(el);
    }
    if (!role) { continue; }
    if (!visible(el)) { continue; }
    items.push({ el: el, role: role, captcha: captcha, v: inView(el) });
  }
  const ordered = items.filter((i) => i.v).concat(items.filter((i) => !i.v)).slice(0, CAP);
  const forms = [];
  const formMap = new Map();
  const elements = ordered.map((it, i) => {
    const id = i + 1;
    E.els.set(id, it.el);
    E.meta.set(id, { role: it.role, captcha: it.captcha });
    const d = describe(it.el, it.role, it.captcha);
    d.id = id;
    d.inView = it.v;
    const f = formOf(it.el);
    if (f && it.role !== 'frame') {
      if (!formMap.has(f)) { formMap.set(f, forms.length); forms.push(formFacts(f)); }
      d.form = formMap.get(f);
    }
    return d;
  });
  return { gen: gen, title: cut(document.title, 120), elements: elements, forms: forms };
};
E.inspect = function (id, gen, fp) {
  const g = get(id, gen, fp);
  if (g.error) { return g; }
  const d = describe(g.el, g.role, g.captcha);
  d.id = id;
  const f = g.role === 'frame' ? null : formOf(g.el);
  if (f) { d.form = 0; }
  return { elem: d, form: f ? formFacts(f) : null };
};
function clickPoint(el) {
  if (el.tagName === 'A' && el.target && el.target !== '_self') { el.target = '_self'; }
  try { el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (e) { }
  const r = el.getBoundingClientRect();
  const doc = el.ownerDocument;
  const vw = doc.documentElement.clientWidth, vh = doc.documentElement.clientHeight;
  const l = Math.max(r.left, 0), t = Math.max(r.top, 0);
  const rr = Math.min(r.right, vw), bb = Math.min(r.bottom, vh);
  if (r.width <= 0 || r.height <= 0 || rr <= l || bb <= t) { return { error: 'hidden' }; }
  const px = (l + rr) / 2, py = (t + bb) / 2;
  let hit = null;
  try {
    const root = el.getRootNode();
    hit = (root && root.elementFromPoint ? root : doc).elementFromPoint(px, py);
  } catch (e) { }
  if (hit && hit !== el && !el.contains(hit)) {
    let ok = false;
    const lab = hit.closest ? hit.closest('label') : null;
    if (lab && lab.control === el) { ok = true; }
    if (!ok && hit.contains(el) && ['A', 'BUTTON', 'LABEL'].includes(hit.tagName)) { ok = true; }
    if (!ok) {
      let byId = null;
      for (const [k, v] of E.els) { if (v === hit || v.contains(hit)) { byId = k; break; } }
      const hr = roleOf(hit);
      return { error: 'covered', by: cut(hr ? nameOf(hit, hr) : textOf(hit), 40), byId: byId };
    }
  }
  const o = offsetOf(el);
  return { ok: true, x: px + o.x, y: py + o.y };
}
E.prepare = function (id, gen, fp, op, replace) {
  const g = get(id, gen, fp);
  if (g.error) { return g; }
  const el = g.el;
  try { if (el.matches(':disabled')) { return { error: 'disabled' }; } } catch (e) { }
  if (op === 'type') {
    if (g.role !== 'textbox') { return { error: 'not_text' }; }
    try { el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (e) { }
    el.focus();
    const single = el.tagName === 'INPUT';
    const multi = el.tagName === 'TEXTAREA' || !single;
    // A text area or editable area with content gets the text at its end, unless asked to replace.
    if (multi && !replace && rawValue(el, 'textbox').length > 0) {
      if (el.tagName === 'TEXTAREA') {
        try { el.setSelectionRange(el.value.length, el.value.length); } catch (e) { }
      } else {
        const s = el.ownerDocument.getSelection();
        if (s) { s.selectAllChildren(el); s.collapseToEnd(); }
      }
      return { ok: true, appended: true };
    }
    if (single || el.tagName === 'TEXTAREA') {
      try { el.select(); } catch (e) { }
    } else {
      const s = el.ownerDocument.getSelection();
      if (s) { s.selectAllChildren(el); }
    }
    return { ok: true, appended: false };
  }
  if (op === 'submit') {
    const f = formOf(el);
    if (!f) { return { error: 'no_form' }; }
    const btn = isSubmit(el) ? el : defaultSubmitter(f);
    if (btn && visible(btn) && !btn.disabled) { return clickPoint(btn); }
    try { f.requestSubmit(); return { ok: true, via: 'form' }; } catch (e) { return { error: 'no_submit' }; }
  }
  return clickPoint(el);
};
E.value = function (id, gen, fp) {
  const g = get(id, gen, fp);
  if (g.error) { return g; }
  return { value: fieldValue(g.el, g.role, 200) };
};
E.scroll = function (how) {
  const h = window.innerHeight * 0.8;
  const full = document.documentElement.scrollHeight;
  if (how === 'up') { window.scrollBy({ top: -h, behavior: 'instant' }); }
  else if (how === 'top') { window.scrollTo({ top: 0, behavior: 'instant' }); }
  else if (how === 'bottom') { window.scrollTo({ top: full, behavior: 'instant' }); }
  else { window.scrollBy({ top: h, behavior: 'instant' }); }
  return { y: Math.round(window.scrollY), height: full, view: window.innerHeight };
};
G.__emily = E;
return E;
})()"#;

/// Runs in the page's own world on every new document: `window.open` loads the address in this
/// tab instead of opening another one (there is only ever one tab).
pub(super) const SINGLE_TAB: &str = "(function () { try { window.open = function (u) { if (u) { try { \
     window.location.href = new URL(String(u), document.baseURI).href; } catch (e) { } } return null; }; \
     ['keydown', 'mousedown', 'input', 'wheel', 'touchstart'].forEach(function (t) { \
     window.addEventListener(t, function () { window.__emilyInput = Date.now(); }, true); }); \
     } catch (e) { } })();";

/// The expression for one call: the library, then `call` (for example `__emily.scroll("down")`).
/// `call` is built by the driver from numbers and JSON-encoded strings only.
pub(super) fn call(call: &str) -> String {
    format!("{LIB}\n;{call}")
}
