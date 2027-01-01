// mek's account pages (docs/accounts.md, step 6): sign-up, sign-in, the mailed links and the security
// settings, over `/api/account`. No library, no inline script, nothing from another origin. Text from the
// server goes in with `textContent`, never as HTML.
"use strict";

const main = () => document.getElementById("main");

// An element: `el("p", {class: "muted"}, "text", child...)`.
function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else if (v === true) node.setAttribute(k, "");
    else if (v !== false && v != null) node.setAttribute(k, String(v));
  }
  for (const c of children.flat()) {
    if (c == null || c === false) continue;
    node.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return node;
}

function show(...children) {
  main().replaceChildren(...children);
  const h = main().querySelector("h1");
  if (h) document.title = `${h.textContent} · mek`;
  const first = main().querySelector("input");
  if (first) first.focus();
}

function go(path) {
  history.pushState(null, "", path);
  route();
}

function link(path, text) {
  return el("a", { href: path, onclick: (e) => { e.preventDefault(); go(path); } }, text);
}

// A call to the API: `{status, body}`. A `POST` sends JSON, as every account route asks.
async function api(method, path, body) {
  const init = { method, credentials: "same-origin", headers: {} };
  if (method === "POST") {
    init.headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body || {});
  }
  let resp;
  try {
    resp = await fetch(path, init);
  } catch {
    return { status: 0, body: { error: { code: "network", message: "mek can't be reached; try again" } } };
  }
  let parsed = null;
  try { parsed = await resp.json(); } catch { parsed = null; }
  return { status: resp.status, body: parsed };
}

function problem(r) {
  if (r.status === 429) return "Too many tries: wait a little and try again.";
  return (r.body && r.body.error && r.body.error.message) || `mek answered ${r.status}`;
}

const status = () => el("p", { class: "error", role: "alert" });

// A form whose submit runs `act(values, say)`; `say(text, ok)` writes under the form.
function form(fields, submit, act, extra) {
  const msg = status();
  const button = el("button", { type: "submit", class: "primary" }, submit);
  const f = el("form", {}, fields, button, msg, extra || []);
  f.addEventListener("submit", async (e) => {
    e.preventDefault();
    const values = Object.fromEntries(new FormData(f).entries());
    button.disabled = true;
    msg.textContent = "";
    msg.className = "error";
    try {
      await act(values, (text, ok) => { msg.textContent = text; msg.className = ok ? "ok" : "error"; });
    } finally {
      button.disabled = false;
    }
  });
  return f;
}

const input = (name, label, type, extra) =>
  el("label", {}, label, el("input", Object.assign({ name, type, required: true }, extra || {})));
const emailField = () => input("email", "Email address", "email", { autocomplete: "username" });
const passwordField = (label, auto) =>
  input("password", label || "Password", "password", { autocomplete: auto || "current-password", maxlength: 128 });
const codeField = () =>
  input("code", "Code from your authenticator app, or a recovery code", "text", {
    autocomplete: "one-time-code", inputmode: "text", spellcheck: "false", autocapitalize: "off",
  });

// ---- Passkeys: base64url between the API's JSON and the browser's buffers.

function fromB64u(s) {
  const b = atob(s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4));
  return Uint8Array.from(b, (c) => c.charCodeAt(0)).buffer;
}
function toB64u(buf) {
  let s = "";
  for (const b of new Uint8Array(buf)) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
const passkeysWork = () => !!(window.PublicKeyCredential && navigator.credentials);

async function makePasskey(options) {
  const o = options.publicKey;
  const publicKey = Object.assign({}, o, {
    challenge: fromB64u(o.challenge),
    user: Object.assign({}, o.user, { id: fromB64u(o.user.id) }),
    excludeCredentials: (o.excludeCredentials || []).map((c) => Object.assign({}, c, { id: fromB64u(c.id) })),
  });
  const cred = await navigator.credentials.create({ publicKey });
  return {
    id: cred.id,
    rawId: toB64u(cred.rawId),
    type: cred.type,
    response: {
      clientDataJSON: toB64u(cred.response.clientDataJSON),
      attestationObject: toB64u(cred.response.attestationObject),
    },
  };
}

async function usePasskey(options) {
  const o = options.publicKey;
  const publicKey = Object.assign({}, o, {
    challenge: fromB64u(o.challenge),
    allowCredentials: (o.allowCredentials || []).map((c) => Object.assign({}, c, { id: fromB64u(c.id) })),
  });
  const cred = await navigator.credentials.get({ publicKey });
  const r = cred.response;
  return {
    id: cred.id,
    rawId: toB64u(cred.rawId),
    type: cred.type,
    response: {
      clientDataJSON: toB64u(r.clientDataJSON),
      authenticatorData: toB64u(r.authenticatorData),
      signature: toB64u(r.signature),
      userHandle: r.userHandle ? toB64u(r.userHandle) : null,
    },
  };
}

// Asks a passkey for `purpose` (`signin`, `code` or `sudo`): its answer, or null with `say` told why.
async function askPasskey(purpose, say) {
  const options = await api("POST", "/api/account/passkey/challenge", { for: purpose });
  if (options.status !== 200) { say(problem(options)); return null; }
  try {
    return await usePasskey(options.body);
  } catch {
    say("The passkey didn't answer. Try again, or use another way.");
    return null;
  }
}

// ---- Pages.

function signIn() {
  const passkey = passkeysWork()
    ? el("button", { type: "button", onclick: async () => {
        const say = (t) => { passkeyMsg.textContent = t; };
        const credential = await askPasskey("signin", say);
        if (!credential) return;
        const r = await api("POST", "/api/account/passkey/signin", { credential });
        if (r.status === 200) done();
        else say(problem(r));
      } }, "Sign in with a passkey")
    : null;
  const passkeyMsg = status();
  show(
    el("h1", {}, "Sign in to mek"),
    form([emailField(), passwordField()], "Sign in", async (v, say) => {
      const r = await api("POST", "/api/account/signin", { email: v.email, password: v.password });
      if (r.status === 200) done();
      else if (r.status === 202) secondStep();
      else say(problem(r));
    }),
    passkey, passkeyMsg,
    el("p", { class: "links" }, link("/account/forgot", "Forgot your password?"), link("/account/signup", "Make an account")),
  );
}

function secondStep() {
  const msg = status();
  show(
    el("h1", {}, "Two-factor"),
    el("p", {}, "Enter the code your authenticator app shows, or one of your recovery codes."),
    form([codeField()], "Verify", async (v, say) => {
      const r = await api("POST", "/api/account/signin/code", { code: v.code.trim() });
      if (r.status === 200) done();
      else say(problem(r));
    }),
    passkeysWork() ? el("button", { type: "button", onclick: async () => {
      const passkey = await askPasskey("code", (t) => { msg.textContent = t; });
      if (!passkey) return;
      const r = await api("POST", "/api/account/signin/code", { passkey });
      if (r.status === 200) done();
      else msg.textContent = problem(r);
    } }, "Use a passkey instead") : null,
    msg,
  );
}

// After a sign-in: where `?next=` says, if it is a path on this site, else the security page.
function done() {
  const next = new URLSearchParams(location.search).get("next");
  // Parsed as the browser will, so a tab or a backslash can't turn a path into another site.
  let to = null;
  try { to = next ? new URL(next, location.origin) : null; } catch { to = null; }
  if (to && to.origin === location.origin) location.assign(to.pathname + to.search + to.hash);
  else go("/account/");
}

function signUp() {
  show(
    el("h1", {}, "Make a mek account"),
    form([
      emailField(),
      passwordField("Password: 15 characters, or 8 with a number and a lowercase letter", "new-password"),
      el("fieldset", {},
        el("legend", {}, "What do you call a proposed change?"),
        el("label", {}, el("input", { type: "radio", name: "term", value: "change-request", checked: true }), "Change request"),
        el("label", {}, el("input", { type: "radio", name: "term", value: "pull-request" }), "Pull request"),
        el("p", { class: "muted" }, "mek says your word everywhere. You can change it later."),
      ),
    ], "Make the account", async (v, say) => {
      const r = await api("POST", "/api/account/signup", { email: v.email, password: v.password, term: v.term });
      if (r.status === 202) {
        show(el("h1", {}, "Check your mail"),
          el("p", {}, "If the address can have an account, it has one now, and mek mailed it a link to verify it."),
          el("p", {}, link("/account/signin", "Sign in")));
      } else say(problem(r));
    }),
    el("p", { class: "links" }, link("/account/signin", "Have an account? Sign in")),
  );
}

// The token of a mailed link is after `#`, so it reaches no server log; it leaves the address bar at once.
function takeToken() {
  const token = location.hash.slice(1);
  if (token) history.replaceState(null, "", location.pathname);
  return token;
}

async function verify() {
  const token = takeToken();
  show(el("h1", {}, "Verifying your address"));
  if (!token) { show(el("h1", {}, "Verify your address"), el("p", { class: "error" }, "This link has no token. Open the one in your mail.")); return; }
  const r = await api("POST", "/api/account/verify", { token });
  if (r.status === 204) show(el("h1", {}, "Address verified"), el("p", {}, link("/account/", "Go to your account")));
  else show(el("h1", {}, "That link didn't work"), el("p", { class: "error" }, problem(r)),
    el("p", {}, "Sign in and ask for a new one from your account page."), el("p", {}, link("/account/signin", "Sign in")));
}

function forgot() {
  show(
    el("h1", {}, "Reset your password"),
    form([emailField()], "Mail me a link", async (v, say) => {
      const r = await api("POST", "/api/account/reset/start", { email: v.email });
      if (r.status === 202) say("If the address has an account, a link good for an hour is on its way.", true);
      else say(problem(r));
    }),
    el("p", { class: "links" }, link("/account/signin", "Sign in")),
  );
}

function reset() {
  const token = takeToken() || sessionStorage.getItem("mek-reset") || "";
  // Kept for this tab only, so a refused password can be tried again from the same link.
  sessionStorage.setItem("mek-reset", token);
  show(
    el("h1", {}, "Choose a new password"),
    form([passwordField("New password", "new-password")], "Set the password", async (v, say) => {
      const r = await api("POST", "/api/account/reset", { token, password: v.password });
      if (r.status === 204) {
        sessionStorage.removeItem("mek-reset");
        show(el("h1", {}, "Password changed"), el("p", {}, "Every device was signed out. Sign in with the new password."),
          el("p", {}, link("/account/signin", "Sign in")));
      } else say(problem(r));
    }),
  );
}

// Runs `call()`; if mek asks for sudo mode first, asks the person to confirm it is them, then runs it again.
async function withSudo(call, say) {
  const r = await call();
  if (!(r.status === 403 && r.body && r.body.error && r.body.error.code === "sudo")) return r;
  const proved = await new Promise((resolve) => {
    const dialog = el("dialog", {});
    const msg = status();
    let proved = false;
    const close = (ok) => { proved = ok; dialog.close(); };
    // Every way out, Esc included, ends here.
    dialog.addEventListener("close", () => { dialog.remove(); resolve(proved); });
    dialog.append(
      el("h2", {}, "Confirm it's you"),
      el("p", { class: "muted" }, "For the next two hours mek won't ask again."),
      form([passwordField()], "Confirm", async (v, s) => {
        const p = await api("POST", "/api/account/sudo", { password: v.password });
        if (p.status === 204) close(true); else s(problem(p));
      }),
      form([el("label", {}, "Or a code", el("input", { name: "code", type: "text", autocomplete: "one-time-code" }))], "Use the code", async (v, s) => {
        const p = await api("POST", "/api/account/sudo", { code: (v.code || "").trim() });
        if (p.status === 204) close(true); else s(problem(p));
      }),
      passkeysWork() ? el("button", { type: "button", onclick: async () => {
        const passkey = await askPasskey("sudo", (t) => { msg.textContent = t; });
        if (!passkey) return;
        const p = await api("POST", "/api/account/sudo", { passkey });
        if (p.status === 204) close(true); else msg.textContent = problem(p);
      } }, "Use a passkey") : null,
      msg,
      el("button", { type: "button", onclick: () => close(false) }, "Cancel"),
    );
    document.body.append(dialog);
    dialog.showModal();
  });
  if (!proved) { say("Not confirmed: nothing changed."); return null; }
  return call();
}

const when = (ms) => (ms ? new Date(ms).toLocaleString() : "never");
const WORDS = {
  signin: "Signed in", signin_failed: "A wrong password", signout: "Signed out", session_ended: "A session ended",
  verified: "Address verified", password_changed: "Password changed", two_factor_on: "Two-factor on",
  two_factor_off: "Two-factor off", recovery_codes: "New recovery codes", passkey_added: "Passkey added",
  passkey_removed: "Passkey removed",
};

async function security() {
  const me = await api("GET", "/api/account");
  if (me.status === 401) { go("/account/signin"); return; }
  if (me.status !== 200) { show(el("h1", {}, "Your account"), el("p", { class: "error" }, problem(me))); return; }
  const a = me.body;
  const [sessions, events, passkeys] = await Promise.all([
    api("GET", "/api/account/sessions"), api("GET", "/api/account/events"), api("GET", "/api/account/passkeys"),
  ]);
  const msg = status();
  const say = (t, ok) => { msg.textContent = t; msg.className = ok ? "ok" : "error"; };
  const again = () => security();

  const address = el("section", {},
    el("h2", {}, "Email address"),
    el("p", {}, el("span", { class: "mono" }, a.email), a.verified ? el("span", { class: "tag" }, "verified") : el("span", { class: "tag" }, "not verified")),
    a.verified ? null : el("button", { type: "button", onclick: async () => {
      const r = await api("POST", "/api/account/verify/resend", {});
      if (r.status === 202) say("A new link is on its way.", true); else say(problem(r));
    } }, "Mail a new verification link"),
  );

  const twoFactor = el("section", {}, el("h2", {}, "Two-factor"));
  if (a.twoFactor) {
    twoFactor.append(
      el("p", {}, `On. ${a.recoveryCodesLeft} recovery codes left.`),
      el("button", { type: "button", onclick: async () => {
        const r = await withSudo(() => api("POST", "/api/account/2fa/recovery", {}), say);
        if (r && r.status === 200) showCodes(r.body.recoveryCodes);
        else if (r) say(problem(r));
      } }, "New recovery codes"),
      " ",
      el("button", { type: "button", class: "danger", onclick: async () => {
        if (!confirm("Turn two-factor off? Your password alone will sign in.")) return;
        const r = await withSudo(() => api("POST", "/api/account/2fa/off", {}), say);
        if (r && r.status === 204) again(); else if (r) say(problem(r));
      } }, "Turn off"),
    );
  } else {
    twoFactor.append(
      el("p", {}, "Off. With it on, a sign-in also asks for a code from an authenticator app."),
      el("button", { type: "button", class: "primary", onclick: async () => {
        const r = await withSudo(() => api("POST", "/api/account/2fa/totp", {}), say);
        if (r && r.status === 200) setUpTotp(r.body); else if (r) say(problem(r));
      } }, "Set up an authenticator app"),
    );
  }

  const keys = (passkeys.body && passkeys.body.passkeys) || [];
  const passkeySection = el("section", {}, el("h2", {}, "Passkeys"),
    passkeys.status === 200 && keys.length ? el("ul", { class: "rows" }, keys.map((p) => el("li", {},
      el("div", {}, el("div", {}, p.name || "Passkey"), el("div", { class: "muted" }, `Added ${when(p.createdAt)}, last used ${when(p.usedAt)}`)),
      el("button", { type: "button", onclick: async () => {
        if (!confirm(`Remove the passkey "${p.name || "Passkey"}"?`)) return;
        const r = await withSudo(() => api("POST", "/api/account/passkeys/remove", { id: p.id }), say);
        if (r && r.status === 204) again(); else if (r) say(problem(r));
      } }, "Remove"),
    ))) : el("p", { class: "muted" }, passkeys.status === 501 ? "Passkeys aren't on for this server." : "None yet. A passkey signs you in with your fingerprint, face or device PIN."),
    passkeysWork() && passkeys.status === 200 ? form([el("label", {}, "Name", el("input", { name: "name", type: "text", maxlength: 64, placeholder: "This laptop" }))], "Add a passkey", async (v, s) => {
      const options = await withSudo(() => api("POST", "/api/account/passkeys/options", {}), s);
      if (!options) return;
      if (options.status !== 200) { s(problem(options)); return; }
      let credential;
      try { credential = await makePasskey(options.body); } catch { s("No passkey was made."); return; }
      const r = await api("POST", "/api/account/passkeys/add", { credential, name: v.name || "" });
      if (r.status === 201) again(); else s(problem(r));
    }) : null,
  );

  const list = (sessions.body && sessions.body.sessions) || [];
  const sessionSection = el("section", {}, el("h2", {}, "Where you're signed in"),
    el("ul", { class: "rows" }, list.map((s) => el("li", {},
      el("div", {}, el("div", {}, s.device || "Unknown browser", s.current ? el("span", { class: "tag" }, "this one") : null),
        el("div", { class: "muted" }, `${s.network || "unknown network"} · since ${when(s.createdAt)} · last seen ${when(s.seenAt)}`)),
      el("button", { type: "button", onclick: async () => {
        const r = await api("POST", "/api/account/sessions/end", { id: s.id });
        if (r.status === 204) { if (s.current) go("/account/signin"); else again(); } else say(problem(r));
      } }, s.current ? "Sign out" : "End"),
    ))),
    list.length > 1 ? el("button", { type: "button", onclick: async () => {
      const r = await api("POST", "/api/account/sessions/end-others", {});
      if (r.status === 200) again(); else say(problem(r));
    } }, "Sign out everywhere else") : null,
  );

  const log = (events.body && events.body.events) || [];
  const logSection = el("section", {}, el("h2", {}, "Security log"),
    el("ul", { class: "rows" }, log.map((e) => el("li", {},
      el("div", {}, el("div", {}, e.count > 1 ? `${WORDS[e.kind] || e.kind}, ${e.count} times` : WORDS[e.kind] || e.kind),
        el("div", { class: "muted" }, [e.device, e.network || (e.count > 1 && "several networks")].filter(Boolean).join(" · "))),
      el("div", { class: "muted" }, e.count > 1 ? `${when(e.first)} to ${when(e.at)}` : when(e.at)),
    ))),
    log.length ? null : el("p", { class: "muted" }, "Nothing yet."),
  );

  const word = el("section", {}, el("h2", {}, "What you call a proposed change"),
    form([el("fieldset", {},
      el("label", {}, el("input", { type: "radio", name: "term", value: "change-request", checked: a.term !== "pull-request" }), "Change request"),
      el("label", {}, el("input", { type: "radio", name: "term", value: "pull-request", checked: a.term === "pull-request" }), "Pull request"),
    )], "Save", async (v, s) => {
      const r = await api("POST", "/api/account/term", { term: v.term });
      if (r.status === 204) s("Saved.", true); else s(problem(r));
    }),
  );

  const remove = el("section", {}, el("h2", {}, "Delete the account"),
    el("p", { class: "muted" }, "Everything mek keeps for it goes, at once. Type the address to confirm."),
    form([el("label", {}, "Email address", el("input", { name: "confirm", type: "email", required: true, autocomplete: "off" }))], "Delete my account", async (v, s) => {
      const r = await withSudo(() => api("POST", "/api/account/delete", { confirm: v.confirm }), s);
      if (r && r.status === 204) show(el("h1", {}, "Account deleted"), el("p", {}, "mek mailed you to say so."));
      else if (r) s(problem(r));
    }),
  );
  remove.querySelector("button").className = "danger";

  show(
    el("h1", {}, "Your account"),
    msg,
    address, twoFactor, passkeySection, sessionSection, logSection, word, remove,
    el("p", {}, el("button", { type: "button", onclick: async () => {
      await api("POST", "/api/account/signout", {});
      go("/account/signin");
    } }, "Sign out")),
  );
}

// A QR code from its rows of `0` and `1`, as SVG with a quiet zone of four modules.
function qrCode(rows) {
  const NS = "http://www.w3.org/2000/svg";
  const n = rows.length + 8;
  const svg = document.createElementNS(NS, "svg");
  svg.setAttribute("viewBox", `0 0 ${n} ${n}`);
  svg.setAttribute("class", "qr");
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", "QR code of the setup link");
  const back = document.createElementNS(NS, "rect");
  back.setAttribute("width", n);
  back.setAttribute("height", n);
  back.setAttribute("fill", "#fff");
  let d = "";
  rows.forEach((row, y) => {
    for (let x = 0; x < row.length; x++) if (row[x] === "1") d += `M${x + 4} ${y + 4}h1v1h-1z`;
  });
  const dark = document.createElementNS(NS, "path");
  dark.setAttribute("d", d);
  dark.setAttribute("fill", "#000");
  svg.append(back, dark);
  return svg;
}

function setUpTotp(setup) {
  const groups = setup.secret.match(/.{1,4}/g).join(" ");
  show(
    el("h1", {}, "Set up an authenticator app"),
    setup.qr ? el("p", {}, "Scan this with your authenticator app.") : null,
    setup.qr ? qrCode(setup.qr) : null,
    el("p", {}, setup.qr ? "Or add an account with this setup key:" : "In your authenticator app, add an account with this setup key:"),
    el("p", { class: "mono secret" }, groups),
    el("p", {}, el("a", { href: setup.uri }, "Open in the authenticator app"), el("span", { class: "muted" }, " on the device that has it")),
    el("p", { class: "muted" }, "Then enter the code it shows to turn two-factor on."),
    form([input("code", "Code from the app", "text", { autocomplete: "one-time-code", inputmode: "numeric", maxlength: 6 })], "Turn on", async (v, say) => {
      const r = await api("POST", "/api/account/2fa/totp/confirm", { code: v.code.trim() });
      if (r.status === 200) showCodes(r.body.recoveryCodes);
      else say(problem(r));
    }),
    el("p", {}, link("/account/", "Cancel")),
  );
}

function showCodes(codes) {
  show(
    el("h1", {}, "Your recovery codes"),
    el("p", {}, "Each signs you in once if you lose your authenticator. Keep them somewhere safe: mek shows them only now."),
    el("div", { class: "codes mono" }, codes.map((c) => el("span", {}, c))),
    el("p", {}, el("button", { type: "button", onclick: () => navigator.clipboard && navigator.clipboard.writeText(codes.join("\n")) }, "Copy")),
    el("p", {}, link("/account/", "I've saved them")),
  );
}

// `mek auth login`: the person types the code the command line shows, sees where it asks from, and decides.
async function device() {
  const me = await api("GET", "/api/account");
  if (me.status === 401) {
    go(`/account/signin?next=${encodeURIComponent(location.pathname + location.search)}`);
    return;
  }
  const given = new URLSearchParams(location.search).get("code") || "";
  show(
    el("h1", {}, "Sign in the command line"),
    el("p", {}, "Enter the code `mek auth login` shows."),
    form([input("user_code", "Code", "text", { value: given, autocomplete: "off", spellcheck: "false", autocapitalize: "characters", placeholder: "XXXX-XXXX" })], "Continue", async (v, say) => {
      const r = await api("POST", "/api/account/device/lookup", { user_code: v.user_code });
      if (r.status === 200) decideDevice(r.body);
      else say(problem(r));
    }),
  );
}

function decideDevice(ask) {
  const msg = status();
  const decide = async (approve) => {
    const call = () => api("POST", "/api/account/device/decide", { user_code: ask.userCode, approve });
    const r = approve ? await withSudo(call, (t) => { msg.textContent = t; }) : await call();
    if (!r) return;
    if (r.status === 204) {
      show(el("h1", {}, approve ? "The command line is signed in" : "Sign-in denied"),
        el("p", {}, approve ? "Go back to your terminal. You can end this session from your account page." : "The command line wasn't signed in."),
        el("p", {}, link("/account/", "Your account")));
    } else msg.textContent = problem(r);
  };
  show(
    el("h1", {}, "Sign in the command line?"),
    el("p", {}, "Something asks to sign in to your account as the command line. Approve only if you ran `mek auth login` yourself, just now, and this code is the one your terminal shows. If someone sent you this link, deny it: approving would give them your account."),
    el("ul", { class: "rows" },
      el("li", {}, el("div", {}, "Code"), el("div", { class: "mono" }, ask.userCode)),
      el("li", {}, el("div", {}, "Device"), el("div", {}, ask.device || "Unknown")),
      el("li", {}, el("div", {}, "Network"), el("div", { class: "mono" }, ask.network)),
      el("li", {}, el("div", {}, "Asked"), el("div", {}, when(ask.createdAt))),
    ),
    el("p", { class: "links" },
      el("button", { type: "button", class: "primary", onclick: () => decide(true) }, "Approve"),
      el("button", { type: "button", onclick: () => decide(false) }, "Deny"),
    ),
    msg,
  );
}

function route() {
  const page = location.pathname.replace(/^\/account\/?/, "").replace(/\/$/, "");
  const pages = { "": security, signin: signIn, signup: signUp, verify, forgot, reset, device };
  (pages[page] || security)();
}

window.addEventListener("popstate", route);
document.addEventListener("DOMContentLoaded", route);
