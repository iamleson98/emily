"use strict";
// Shared by the Setup and Settings pages: the line to Rust, events from Rust, small helpers.
// Everything that comes from Rust is shown with textContent, never as HTML.
var handlers = {};
window.emily = {
  on: function (name, payload) {
    (handlers[name] || []).forEach(function (f) { f(payload); });
  },
};
function listen(name, f) {
  (handlers[name] = handlers[name] || []).push(f);
}
function send(message) {
  window.ipc.postMessage(JSON.stringify(message));
}
function $(selector, root) {
  return (root || document).querySelector(selector);
}
// h("div", {class: "card", onclick: f}, child, "text", [more children])
function h(tag, props) {
  var e = document.createElement(tag);
  var p = props || {};
  Object.keys(p).forEach(function (k) {
    var v = p[k];
    if (v === null || v === undefined || v === false) return;
    if (k === "class") e.className = v;
    else if (k === "text") e.textContent = v;
    else if (k === "value") e.value = v;
    else if (k === "checked") e.checked = !!v;
    else if (k === "disabled") e.disabled = !!v;
    else if (k.slice(0, 2) === "on") e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v === true ? "" : String(v));
  });
  Array.prototype.slice.call(arguments, 2).forEach(function add(kid) {
    if (kid === null || kid === undefined || kid === false) return;
    if (Array.isArray(kid)) { kid.forEach(add); return; }
    e.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
  });
  return e;
}
function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}
function meterBar() {
  var fill = h("div");
  var box = h("div", { class: "meter" }, fill);
  box.set = function (level) {
    fill.style.width = Math.round(Math.max(0, Math.min(1, level)) * 100) + "%";
  };
  return box;
}
function progressBar() {
  var fill = h("div");
  var box = h("div", { class: "bar" }, fill);
  box.set = function (pct) {
    fill.style.width = Math.max(0, Math.min(100, pct)) + "%";
  };
  return box;
}
function showFatal(text) {
  document.body.prepend(h("div", { class: "banner", style: "margin:16px" }, text));
}
listen("fatal", function (p) { showFatal(p.text); });
window.addEventListener("error", function (e) {
  showFatal("Something went wrong in this window: " + e.message);
});
// Dropping a file or following a link must never leave the page.
document.addEventListener("dragover", function (e) { e.preventDefault(); });
document.addEventListener("drop", function (e) { e.preventDefault(); });
document.addEventListener("click", function (e) {
  var a = e.target.closest && e.target.closest("a");
  if (a) e.preventDefault();
});
