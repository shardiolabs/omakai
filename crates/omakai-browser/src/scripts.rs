//! Compact JavaScript helpers evaluated in the page via CDP `Runtime.evaluate`.

/// Shared tamper-resistant DOM helpers that compute the security-relevant target fingerprint
/// (`url`, `tag`, `type`, `label`, `href`, `guarded`, `action`) in an isolated world.
/// Used identically by both `SNAPSHOT_JS` and `verify_target_js` so authorization decisions and
/// pre-action verification can never drift apart. Never reads `el.value`.
macro_rules! target_fingerprint_helpers_js {
    () => {
        r#"
  const clean = s => String(s || "").replace(/\s+/g, " ").trim();
  const resolve = raw => {
    raw = String(raw || "").trim();
    if (!raw) return "";
    try {
      const u = new URL(raw, document.baseURI || location.href);
      u.username = "";
      u.password = "";
      const origin = u.origin && u.origin !== "null" ? u.origin : (u.protocol + "//" + u.host);
      const tail = (u.pathname + u.search + u.hash).slice(0, 160);
      return origin + tail;
    } catch (_) {
      return raw.slice(0, 200);
    }
  };
  // A form answers `form.action` and `form.querySelectorAll` with a field of that name when
  // it has one, so a form is only read through the prototype.
  const proto = typeof Element !== "undefined" && Element.prototype;
  const getAttrFn = proto && typeof proto.getAttribute === "function" ? proto.getAttribute : null;
  const qsaFn = proto && typeof proto.querySelectorAll === "function" ? proto.querySelectorAll : null;
  const closestFn = proto && typeof proto.closest === "function" ? proto.closest : null;
  const attr = (el, k) => String((getAttrFn ? getAttrFn.call(el, k) : el.getAttribute(k)) || "");
  const within = (form, sel) => {
    if (qsaFn) return Array.from(qsaFn.call(form, sel));
    return typeof form.querySelectorAll === "function" ? Array.from(form.querySelectorAll(sel)) : [];
  };
  // The form's own list of controls has the ones tied to it from outside by `form=`, which
  // are sent with it as surely as the ones inside. Read through the prototype too: a field
  // named `elements` answers for `form.elements`.
  const formProto = typeof HTMLFormElement !== "undefined" && HTMLFormElement.prototype;
  const elementsDesc = formProto && Object.getOwnPropertyDescriptor(formProto, "elements");
  const listed = form => (elementsDesc && elementsDesc.get ? Array.from(elementsDesc.get.call(form)) : []);
  const fields = form => listed(form).concat(within(form, "input,textarea"));
  const shadowDesc = proto && Object.getOwnPropertyDescriptor(proto, "shadowRoot");
  // A frame, a custom element (a tag name with a hyphen) or a shadow root: what is inside
  // cannot be read from here, and may be the password or card field.
  const unreadable = el => {
    const tag = String(el.tagName || "").toLowerCase();
    if (tag === "iframe" || tag === "frame" || tag === "object" || tag === "embed" || tag.indexOf("-") !== -1) return true;
    return !!(shadowDesc && shadowDesc.get ? shadowDesc.get.call(el) : el.shadowRoot);
  };
  const SECRET = /pass|pwd|secret|token|otp|2fa|mfa|\bpin\b|one.?time|verif|security.?code|auth.?code|cvv|cvc|card|iban|ssn|social.?security|api.?key|private.?key|seed.?phrase|recovery/i;
  const inputProto = typeof HTMLInputElement !== "undefined" && HTMLInputElement.prototype;
  const filesDesc = inputProto && Object.getOwnPropertyDescriptor(inputProto, "files");
  const inputTypeDesc = inputProto && Object.getOwnPropertyDescriptor(inputProto, "type");
  const typeOf = (el, tag) => {
    if (tag !== "input") return "";
    try {
      const raw = inputTypeDesc && inputTypeDesc.get ? inputTypeDesc.get.call(el) : el.type;
      return String(raw || attr(el, "type") || "text").trim().toLowerCase();
    } catch (_) {
      return String(attr(el, "type") || "text").trim().toLowerCase();
    }
  };
  const hasSelectedFile = el => {
    try {
      const files = filesDesc && filesDesc.get ? filesDesc.get.call(el) : el.files;
      return !(files && typeof files.length === "number" && files.length === 0);
    } catch (_) {
      return true;
    }
  };
  // Whether a field takes a password, a code, a card or a file. Decided from its attributes
  // alone, never from what it holds (except checking whether a sibling file input has a file).
  const secretField = (el, inFormCheck) => {
    const tag = String(el.tagName || "").toLowerCase();
    if (tag !== "input" && tag !== "textarea") return false;
    const type = tag === "input" ? typeOf(el, tag) : "";
    if (type === "password") return true;
    // Direct interaction with a file input always asks. A sibling empty file input inside a
    // search or composer form holds no file and cannot upload anything on submit, whereas one
    // with a selected file keeps the whole form guarded.
    if (type === "file") return !inFormCheck || hasSelectedFile(el);
    // A hidden field is the page's own (a request token), not something a person enters.
    if (type === "hidden") return false;
    if (/password|one-time-code|cc-|webauthn/.test(attr(el, "autocomplete").toLowerCase())) return true;
    return SECRET.test(["name", "id", "placeholder", "aria-label", "title"].map(k => attr(el, k)).join(" "));
  };
  const formOf = el => {
    if (el.form) return el.form;
    if (closestFn) return closestFn.call(el, "form");
    return typeof el.closest === "function" ? el.closest("form") : null;
  };
  const isSubmitter = (el, tag, type) => {
    if (tag === "button") {
      const t = attr(el, "type").trim().toLowerCase();
      return t !== "button" && t !== "reset";
    }
    return tag === "input" && (type === "submit" || type === "image");
  };
  // True for a secret field and for everything in a form that has one, or that holds
  // something whose inside cannot be read: sending that form sends the secret. Anything
  // that cannot be read counts as secret.
  const guardedOf = (el, form, cache) => {
    try {
      if (secretField(el, false)) return true;
      if (!form) return false;
      if (cache && cache.has(form)) return cache.get(form);
      const res = fields(form).some(f => secretField(f, true)) || listed(form).concat(within(form, "*")).some(unreadable);
      if (cache) cache.set(form, res);
      return res;
    } catch (_) {
      return true;
    }
  };
  // Where the element's form is sent, when it has one and the form names an address.
  // Only submitter controls honor `formaction`; a non-submitter input's `formaction` cannot
  // mask its owning form's `action`.
  const actionOf = (el, form, tag, type) => {
    try {
      const rawSub = isSubmitter(el, tag, type) ? attr(el, "formaction").trim() : "";
      const rawForm = form ? attr(form, "action").trim() : "";
      return resolve(rawSub || rawForm);
    } catch (_) {
      return "about:invalid";
    }
  };
  // The attribute, not `el.href`: on an SVG link that property is an object, and its text
  // would resolve to an address on this site whatever the link really opens.
  const resolveHref = (el, tag) => (tag === "a" ? resolve(attr(el, "href")) : "");
  const labelFor = (el, tag, type) => {
    const safeBtnVal = (tag === "input" && (type === "submit" || type === "button" || type === "reset"))
      ? attr(el, "value")
      : "";
    return clean(
      el.innerText
      || safeBtnVal
      || attr(el, "placeholder")
      || attr(el, "aria-label")
      || attr(el, "title")
      || ""
    ).slice(0, 100);
  };
  const fingerprintOf = (el, cache) => {
    const tag = String(el.tagName || "").toLowerCase();
    const type = typeOf(el, tag);
    const label = labelFor(el, tag, type);
    const href = resolveHref(el, tag);
    const form = formOf(el);
    return {
      url: String(location.href || ""),
      tag,
      type,
      label,
      href,
      guarded: guardedOf(el, form, cache),
      action: actionOf(el, form, tag, type)
    };
  };
"#
    };
}

const TARGET_FINGERPRINT_HELPERS_JS: &str = target_fingerprint_helpers_js!();

/// Collect page metadata, clean visible text, and indexed interactive elements.
/// Assigns `data-omakai-ref="<n>"` so follow-up `click`/`type` calls can use small integers.
/// Never reads `el.value` so sensitive fields (passwords, OTPs, card numbers) cannot leak.
pub(crate) const SNAPSHOT_JS: &str = concat!(
    r#"(() => {
  const MAX_REFS = 60;
  const MAX_TEXT = 6000;
  const visible = el => {
    if (!el || el.hidden) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || style.opacity === "0") return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };"#,
    target_fingerprint_helpers_js!(),
    r#"
  const secretForms = new Map();
  document.querySelectorAll("[data-omakai-ref]").forEach(el => el.removeAttribute("data-omakai-ref"));
  const selector = [
    "a[href]",
    "button",
    "input:not([type=hidden])",
    "textarea",
    "select",
    "[role=button]",
    "[role=link]",
    "[role=textbox]",
    "[role=searchbox]",
    "[role=tab]",
    "[role=menuitem]",
    "[role=checkbox]",
    "[role=radio]",
    "[contenteditable=true]"
  ].join(",");
  const refs = [];
  let refsTruncated = false;
  let idx = 1;
  for (const el of document.querySelectorAll(selector)) {
    if (!visible(el)) continue;
    if (refs.length >= MAX_REFS) {
      refsTruncated = true;
      break;
    }
    el.setAttribute("data-omakai-ref", String(idx));
    const fp = fingerprintOf(el, secretForms);
    const role = attr(el, "role");
    // Prefer visible text over ARIA/title so a page cannot mask a visible button label.
    refs.push({ ref: idx, tag: fp.tag, type: fp.type, role, label: fp.label, href: fp.href, guarded: fp.guarded, action: fp.action });
    idx += 1;
  }
  const fullText = clean(document.body ? document.body.innerText : "");
  const textTruncated = fullText.length > MAX_TEXT;
  const bodyText = fullText.slice(0, MAX_TEXT);
  return {
    url: String(location.href || ""),
    title: clean(document.title || ""),
    scrollY: Math.round(window.scrollY || 0),
    scrollHeight: Math.round((document.documentElement && document.documentElement.scrollHeight) || 0),
    refs,
    refsTruncated,
    text: bodyText,
    textTruncated
  };
})()"#
);

/// Full security-relevant target fingerprint verified in-page right before clicking or typing
/// (and after humanized pointer glides) so a hostile page cannot move `data-omakai-ref` or
/// mutate an element's type, guarded status, or form destination between snapshot and action.
#[derive(Clone, Copy)]
pub(crate) struct ExpectedRef<'a> {
    pub(crate) url: &'a str,
    pub(crate) tag: &'a str,
    pub(crate) input_type: &'a str,
    pub(crate) label: &'a str,
    pub(crate) href: &'a str,
    pub(crate) guarded: bool,
    pub(crate) action: &'a str,
}

impl<'a> ExpectedRef<'a> {
    pub(crate) fn from_cached(url: &'a str, item: &'a crate::cdp::CachedRef) -> Self {
        Self {
            url,
            tag: &item.tag,
            input_type: &item.input_type,
            label: &item.label,
            href: &item.href,
            guarded: item.guarded,
            action: &item.action,
        }
    }
}

/// Target check embedded atomically in `click_js` / `type_js`: either a full cached `ref`
/// fingerprint or the exact page URL approved for a selector call.
#[derive(Clone, Copy)]
pub(crate) enum ExpectedTarget<'a> {
    Ref(ExpectedRef<'a>),
    Url(&'a str),
}

fn verify_target_js(expected: Option<ExpectedTarget<'_>>) -> String {
    match expected {
        None => "\n  const __omakaiVerifyTarget = () => null;".into(),
        Some(ExpectedTarget::Url(url)) => {
            let url_json = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const __omakaiVerifyTarget = () => {{
    if (String(location.href || "") !== {url_json}) {{
      return {{ ok: false, staleRef: true, error: "Page URL changed since approval. Run browser__snapshot again before acting." }};
    }}
    return null;
  }};"#
            )
        }
        Some(ExpectedTarget::Ref(exp)) => {
            let url_json = serde_json::to_string(exp.url).unwrap_or_else(|_| "\"\"".into());
            let tag_json = serde_json::to_string(exp.tag).unwrap_or_else(|_| "\"\"".into());
            let type_json = serde_json::to_string(exp.input_type).unwrap_or_else(|_| "\"\"".into());
            let label_json = serde_json::to_string(exp.label).unwrap_or_else(|_| "\"\"".into());
            let href_json = serde_json::to_string(exp.href).unwrap_or_else(|_| "\"\"".into());
            let guarded_json = if exp.guarded { "true" } else { "false" };
            let action_json = serde_json::to_string(exp.action).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const __omakaiVerifyTarget = (targetEl, checkLabel) => {{{helpers}
    const cur = fingerprintOf(targetEl);
    const curUrl = cur.url;
    if (curUrl !== {url_json}) {{
      return {{ ok: false, staleRef: true, error: "Page URL changed since the last snapshot. Run browser__snapshot again before acting." }};
    }}
    if (cur.tag !== {tag_json}) {{
      return {{ ok: false, staleRef: true, error: "Element ref changed since the last snapshot (page navigated or DOM moved the ref). Run browser__snapshot again before acting." }};
    }}
    if (cur.type !== {type_json} || cur.guarded !== {guarded_json}) {{
      return {{ ok: false, staleRef: true, error: "Element ref changed since the last snapshot (field type or guarded status changed). Run browser__snapshot again before acting." }};
    }}
    if (cur.action !== {action_json}) {{
      return {{ ok: false, staleRef: true, error: "Element ref changed since the last snapshot (form action destination changed). Run browser__snapshot again before acting." }};
    }}
    if ((checkLabel && cur.label !== {label_json}) || cur.href !== {href_json}) {{
      return {{ ok: false, staleRef: true, error: "Element ref changed since the last snapshot (page navigated or DOM moved the ref). Run browser__snapshot again before acting." }};
    }}
    return null;
  }};"#,
                helpers = TARGET_FINGERPRINT_HELPERS_JS,
            )
        }
    }
}

/// Smoothly scroll the verified target element into view and animate a human-like virtual pointer
/// along a curved cubic Bézier trajectory (minimum-jerk velocity profile) before `click_js` or
/// `type_js` acts. Uses only DOM element creation (`createElementNS`, no `innerHTML`) so strict
/// Trusted Types CSPs never reject it, and never reads `el.value`.
pub(crate) fn glide_pointer_js(
    ref_id: Option<u64>,
    selector: Option<&str>,
    expected: Option<ExpectedTarget<'_>>,
    click_ripple: bool,
) -> String {
    let target = target_expr(ref_id, selector);
    let verify = verify_target_js(expected);
    let ripple = if click_ripple { "true" } else { "false" };
    format!(
        r##"(async () => {{
  if (typeof requestAnimationFrame !== "function" || typeof document === "undefined" || !document.documentElement) {{
    return {{ ok: false, skipped: true }};
  }}
  const el = {target};
  if (!el) return {{ ok: false, staleRef: true, error: "Element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
  const __preVerifyErr = __omakaiVerifyTarget(el, true);
  if (__preVerifyErr) return __preVerifyErr;

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const nextFrame = () => new Promise((r) => requestAnimationFrame(r));

  const vw = Math.max(window.innerWidth || 800, 1);
  const vh = Math.max(window.innerHeight || 600, 1);
  let rect = el.getBoundingClientRect();
  if (rect.width <= 0 && rect.height <= 0) return {{ ok: false }};

  // Smoothly scroll into the middle of the viewport when the element sits near or past an edge.
  if (rect.top < 56 || rect.bottom > vh - 56 || rect.left < 24 || rect.right > vw - 24) {{
    try {{
      el.scrollIntoView({{ behavior: "smooth", block: "center", inline: "center" }});
    }} catch (_) {{
      el.scrollIntoView({{ block: "center", inline: "center" }});
    }}
    const scrollDeadline = performance.now() + 460;
    let prevTop = rect.top;
    let stable = 0;
    while (performance.now() < scrollDeadline && stable < 3) {{
      await nextFrame();
      rect = el.getBoundingClientRect();
      if (Math.abs(rect.top - prevTop) < 0.75) stable++;
      else stable = 0;
      prevTop = rect.top;
    }}
  }}

  rect = el.getBoundingClientRect();
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const seedBase = Math.abs(Math.round(rect.left * 31 + rect.top * 17 + rect.width * 7));
  const frac1 = ((seedBase * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
  const frac2 = (((seedBase ^ 0x5bd1e995) * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff;
  const aimX = (frac1 - 0.5) * Math.min(rect.width * 0.24, 18);
  const aimY = (frac2 - 0.5) * Math.min(rect.height * 0.24, 8);
  const tx = clamp(rect.left + rect.width * 0.5 + aimX, 6, vw - 6);
  const ty = clamp(rect.top + rect.height * 0.5 + aimY, 6, vh - 6);

  const SVG_NS = "http://www.w3.org/2000/svg";
  const HOST_ID = "__omakai_virtual_pointer";
  let host = document.getElementById(HOST_ID);
  if (!host) {{
    host = document.createElement("div");
    host.id = HOST_ID;
    host.setAttribute("aria-hidden", "true");
    host.style.cssText =
      "position:fixed;left:0;top:0;width:28px;height:28px;pointer-events:none;" +
      "z-index:2147483647;will-change:transform,opacity;transition:opacity 220ms ease;" +
      "filter:drop-shadow(0 2px 4px rgba(0,0,0,0.45));";
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("width", "26");
    svg.setAttribute("height", "26");
    svg.setAttribute("viewBox", "0 0 24 24");
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", "M2.5 1.5 L2.5 19.5 L7.2 15.2 L10.6 22.0 L13.4 20.6 L10.0 13.8 L16.2 13.8 Z");
    path.setAttribute("fill", "#11131a");
    path.setAttribute("stroke", "#ffffff");
    path.setAttribute("stroke-width", "1.7");
    path.setAttribute("stroke-linejoin", "round");
    svg.appendChild(path);
    host.appendChild(svg);
    document.documentElement.appendChild(host);
  }}
  const prevX = host.dataset.x !== undefined ? Number(host.dataset.x) : NaN;
  const prevY = host.dataset.y !== undefined ? Number(host.dataset.y) : NaN;
  let sx;
  let sy;
  if (Number.isFinite(prevX) && Number.isFinite(prevY)) {{
    sx = clamp(prevX, 6, vw - 6);
    sy = clamp(prevY, 6, vh - 6);
  }} else {{
    sx = tx > vw * 0.45 ? vw * 0.18 : vw * 0.82;
    sy = ty > vh * 0.45 ? vh * 0.22 : vh * 0.78;
  }}
  const myGen = String((Number(host.dataset.fadeGen) || 0) + 1);
  host.dataset.fadeGen = myGen;
  host.style.opacity = "1";

  const dx = tx - sx;
  const dy = ty - sy;
  const dist = Math.hypot(dx, dy);
  const setPos = (x, y, scale) => {{
    host.dataset.x = String(x);
    host.dataset.y = String(y);
    host.style.transform = "translate3d(" + (x - 2).toFixed(2) + "px," + (y - 1).toFixed(2) + "px,0) scale(" + scale + ")";
  }};
  setPos(sx, sy, 1);

  if (dist >= 3) {{
    const nx = -dy / dist;
    const ny = dx / dist;
    const sign = frac1 >= 0.5 ? 1 : -1;
    const bow1 = Math.min(92, dist * (0.09 + 0.08 * frac2)) * sign;
    const bow2 = Math.min(46, dist * (0.02 + 0.04 * frac1)) * -sign;
    const c1x = sx + dx * 0.28 + nx * bow1;
    const c1y = sy + dy * 0.28 + ny * bow1;
    const c2x = sx + dx * 0.72 + nx * bow2;
    const c2y = sy + dy * 0.72 + ny * bow2;

    // Fitts's-law duration with minimum-jerk velocity profile (zero velocity & acceleration at ends).
    const dur = Math.min(760, Math.max(290, 210 + Math.sqrt(dist) * 19));
    const start = performance.now();
    let hovered = false;
    while (true) {{
      await nextFrame();
      const t = Math.min(1, (performance.now() - start) / dur);
      const u = t * t * t * (10 + t * (-15 + 6 * t));
      const inv = 1 - u;
      const sway = 0.85 * Math.sin(t * Math.PI * 2) * Math.sin(t * Math.PI);
      const px = inv * inv * inv * sx + 3 * inv * inv * u * c1x + 3 * inv * u * u * c2x + u * u * u * tx + nx * sway;
      const py = inv * inv * inv * sy + 3 * inv * inv * u * c1y + 3 * inv * u * u * c2y + u * u * u * ty + ny * sway;
      setPos(px, py, 1);
      if (!hovered && t > 0.78 && px >= rect.left && px <= rect.right && py >= rect.top && py <= rect.bottom) {{
        hovered = true;
        try {{
          el.dispatchEvent(new MouseEvent("mouseover", {{ bubbles: true, clientX: px, clientY: py }}));
          el.dispatchEvent(new MouseEvent("mouseenter", {{ bubbles: false, clientX: px, clientY: py }}));
        }} catch (_) {{}}
      }}
      if (t >= 1) break;
    }}
  }}

  setPos(tx, ty, 1);

  // Human landing settle pause before pressing.
  await sleep(75);

  // Re-verify after glide and hover events so mouseover/timer mutations abort before clicking.
  const postEl = {target};
  if (!postEl || postEl !== el) {{
    try {{ host.style.opacity = "0"; }} catch (_) {{}}
    return {{ ok: false, staleRef: true, error: "Element ref changed during pointer glide. Run browser__snapshot again before acting." }};
  }}
  const __postGlideErr = __omakaiVerifyTarget(postEl, true);
  if (__postGlideErr) {{
    try {{ host.style.opacity = "0"; }} catch (_) {{}}
    return __postGlideErr;
  }}

  if ({ripple}) {{
    setPos(tx, ty, 0.86);
    const ring = document.createElement("div");
    ring.setAttribute("aria-hidden", "true");
    ring.style.cssText =
      "position:fixed;left:" + tx.toFixed(1) + "px;top:" + ty.toFixed(1) + "px;" +
      "width:10px;height:10px;margin:-5px 0 0 -5px;border-radius:9999px;" +
      "border:2px solid rgba(110,195,255,0.92);pointer-events:none;z-index:2147483646;" +
      "transform:scale(0.6);opacity:0.95;transition:transform 260ms ease-out,opacity 260ms ease-out;";
    document.documentElement.appendChild(ring);
    await nextFrame();
    ring.style.transform = "scale(3.1)";
    ring.style.opacity = "0";
    await sleep(90);
    setPos(tx, ty, 1);
    await sleep(45);
    setTimeout(() => {{ try {{ ring.remove(); }} catch (_) {{}} }}, 260);
  }}

  setTimeout(() => {{
    try {{
      if (host.dataset.fadeGen === myGen) host.style.opacity = "0";
    }} catch (_) {{}}
  }}, 950);

  return {{ ok: true, x: tx, y: ty }};
}})()"##
    )
}

/// Resolve an element by numeric `ref` or CSS selector, verify it matches the approved
/// snapshot ref or page URL when `expected` is provided, scroll into view, and click it.
pub(crate) fn click_js(ref_id: Option<u64>, selector: Option<&str>, expected: Option<ExpectedTarget<'_>>) -> String {
    let target = target_expr(ref_id, selector);
    let verify = verify_target_js(expected);
    format!(
        r#"(() => {{
  const el = {target};
  if (!el) return {{ ok: false, staleRef: true, error: "Element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
  const __verifyErr = __omakaiVerifyTarget(el, true);
  if (__verifyErr) return __verifyErr;
  el.scrollIntoView({{ block: "center", inline: "center" }});
  if (typeof el.focus === "function") el.focus();
  el.click();
  const clickedTag = el.tagName.toLowerCase();
  const clickedType = clickedTag === "input" ? String(el.type || "text").toLowerCase() : "";
  const clickedBtnVal = (clickedTag === "input" && (clickedType === "submit" || clickedType === "button" || clickedType === "reset"))
    ? (el.getAttribute("value") || "")
    : "";
  const label = String(
    el.innerText
    || clickedBtnVal
    || el.getAttribute("placeholder")
    || el.getAttribute("aria-label")
    || el.getAttribute("title")
    || el.tagName
    || ""
  ).replace(/\s+/g, " ").trim().slice(0, 100);
  return {{ ok: true, tag: clickedTag, label, url: String(location.href || "") }};
}})()"#
    )
}

/// Human-like search interaction on a search-engine homepage (used only when
/// `[browser] humanized = true`): glides the virtual pointer to the search input, clicks to
/// focus it, types `query` character-by-character with natural cadence so live autocomplete
/// reacts, pauses briefly, and submits the same-origin form.
pub(crate) fn humanized_search_js(selector: &str, query: &str) -> String {
    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let query_json = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
    format!(
        r##"(async () => {{
  if (typeof requestAnimationFrame !== "function" || typeof document === "undefined" || !document.documentElement) {{
    return {{ ok: false, skipped: true }};
  }}
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const nextFrame = () => new Promise((r) => requestAnimationFrame(r));

  const findBox = () => Array.from(document.querySelectorAll({sel_json})).find((n) => {{
    const r = n.getBoundingClientRect();
    const st = window.getComputedStyle ? getComputedStyle(n) : null;
    if (st && (st.display === "none" || st.visibility === "hidden")) return false;
    return r.width > 20 && r.height > 12;
  }});
  let el = findBox();
  const waitDeadline = performance.now() + 1200;
  while (!el && performance.now() < waitDeadline) {{
    await sleep(80);
    el = findBox();
  }}
  if (!el) return {{ ok: false, error: "search input not found" }};
  const tag = el.tagName.toLowerCase();
  const kind = tag === "input" ? String(el.type || "text").toLowerCase() : "";
  if (kind === "password" || kind === "file") return {{ ok: false, error: "guarded input" }};
  const form = el.form || (typeof el.closest === "function" ? el.closest("form") : null);
  if (form) {{
    const rawAct = Element.prototype.getAttribute.call(form, "action") || "";
    try {{
      const dest = new URL(rawAct || location.href, location.href);
      if (dest.origin !== location.origin) return {{ ok: false, error: "cross-origin form" }};
    }} catch (_) {{
      return {{ ok: false, error: "invalid form action" }};
    }}
  }}

  const vw = Math.max(window.innerWidth || 800, 1);
  const vh = Math.max(window.innerHeight || 600, 1);
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const rect = el.getBoundingClientRect();
  const tx = clamp(rect.left + Math.min(rect.width * 0.35, 110), 8, vw - 8);
  const ty = clamp(rect.top + rect.height * 0.5, 8, vh - 8);

  const SVG_NS = "http://www.w3.org/2000/svg";
  const HOST_ID = "__omakai_virtual_pointer";
  let host = document.getElementById(HOST_ID);
  if (!host) {{
    host = document.createElement("div");
    host.id = HOST_ID;
    host.setAttribute("aria-hidden", "true");
    host.style.cssText =
      "position:fixed;left:0;top:0;width:28px;height:28px;pointer-events:none;" +
      "z-index:2147483647;will-change:transform,opacity;transition:opacity 220ms ease;" +
      "filter:drop-shadow(0 2px 4px rgba(0,0,0,0.45));";
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("width", "26");
    svg.setAttribute("height", "26");
    svg.setAttribute("viewBox", "0 0 24 24");
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", "M2.5 1.5 L2.5 19.5 L7.2 15.2 L10.6 22.0 L13.4 20.6 L10.0 13.8 L16.2 13.8 Z");
    path.setAttribute("fill", "#11131a");
    path.setAttribute("stroke", "#ffffff");
    path.setAttribute("stroke-width", "1.7");
    path.setAttribute("stroke-linejoin", "round");
    svg.appendChild(path);
    host.appendChild(svg);
    document.documentElement.appendChild(host);
  }}
  const prevX = host.dataset.x !== undefined ? Number(host.dataset.x) : NaN;
  const prevY = host.dataset.y !== undefined ? Number(host.dataset.y) : NaN;
  const sx = Number.isFinite(prevX) ? clamp(prevX, 8, vw - 8) : vw * 0.22;
  const sy = Number.isFinite(prevY) ? clamp(prevY, 8, vh - 8) : vh * 0.72;
  const myGen = String((Number(host.dataset.fadeGen) || 0) + 1);
  host.dataset.fadeGen = myGen;
  host.style.opacity = "1";

  const setPos = (x, y, scale) => {{
    host.dataset.x = String(x);
    host.dataset.y = String(y);
    host.style.transform = "translate3d(" + (x - 2).toFixed(2) + "px," + (y - 1).toFixed(2) + "px,0) scale(" + scale + ")";
  }};
  setPos(sx, sy, 1);

  const dx = tx - sx;
  const dy = ty - sy;
  const dist = Math.hypot(dx, dy);
  if (dist >= 3) {{
    const nx = -dy / dist;
    const ny = dx / dist;
    const bow1 = Math.min(82, dist * 0.13);
    const bow2 = Math.min(36, dist * 0.04);
    const c1x = sx + dx * 0.28 + nx * bow1;
    const c1y = sy + dy * 0.28 + ny * bow1;
    const c2x = sx + dx * 0.72 + nx * bow2;
    const c2y = sy + dy * 0.72 + ny * bow2;
    const dur = Math.min(680, Math.max(300, 220 + Math.sqrt(dist) * 18));
    const start = performance.now();
    while (true) {{
      await nextFrame();
      const t = Math.min(1, (performance.now() - start) / dur);
      const u = t * t * t * (10 + t * (-15 + 6 * t));
      const inv = 1 - u;
      const sway = 0.8 * Math.sin(t * Math.PI * 2) * Math.sin(t * Math.PI);
      const px = inv * inv * inv * sx + 3 * inv * inv * u * c1x + 3 * inv * u * u * c2x + u * u * u * tx + nx * sway;
      const py = inv * inv * inv * sy + 3 * inv * inv * u * c1y + 3 * inv * u * u * c2y + u * u * u * ty + ny * sway;
      setPos(px, py, 1);
      if (t >= 1) break;
    }}
  }}
  setPos(tx, ty, 1);
  await sleep(65);

  // Click into the search box with press scale + ripple.
  setPos(tx, ty, 0.86);
  const ring = document.createElement("div");
  ring.setAttribute("aria-hidden", "true");
  ring.style.cssText =
    "position:fixed;left:" + tx.toFixed(1) + "px;top:" + ty.toFixed(1) + "px;" +
    "width:10px;height:10px;margin:-5px 0 0 -5px;border-radius:9999px;" +
    "border:2px solid rgba(110,195,255,0.92);pointer-events:none;z-index:2147483646;" +
    "transform:scale(0.6);opacity:0.95;transition:transform 260ms ease-out,opacity 260ms ease-out;";
  document.documentElement.appendChild(ring);
  await nextFrame();
  ring.style.transform = "scale(3.0)";
  ring.style.opacity = "0";
  await sleep(80);
  setPos(tx, ty, 1);
  if (typeof el.focus === "function") el.focus();
  if (typeof el.click === "function") el.click();
  setTimeout(() => {{ try {{ ring.remove(); }} catch (_) {{}} }}, 260);
  await sleep(110);

  // Type query character-by-character with human cadence.
  const query = {query_json};
  const proto = Object.getPrototypeOf(el);
  const desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
  const setVal = (v) => {{
    if (desc && desc.set) desc.set.call(el, v);
    else el.value = v;
  }};
  let typed = "";
  const chars = Array.from(query);
  for (let i = 0; i < chars.length; i++) {{
    const ch = chars[i];
    typed += ch;
    el.dispatchEvent(new KeyboardEvent("keydown", {{ key: ch, bubbles: true }}));
    setVal(typed);
    try {{
      el.dispatchEvent(new InputEvent("input", {{ data: ch, inputType: "insertText", bubbles: true }}));
    }} catch (_) {{
      el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    }}
    el.dispatchEvent(new KeyboardEvent("keyup", {{ key: ch, bubbles: true }}));
    const jitter = ((i * 37 + ch.charCodeAt(0) * 13) % 34);
    const base = ch === " " ? 82 : 44;
    await sleep(base + jitter);
  }}

  // Brief natural pause before submitting so the query and autocomplete are readable.
  await sleep(280);
  let submitted = false;
  if (form && typeof HTMLFormElement !== "undefined" && typeof HTMLFormElement.prototype.requestSubmit === "function") {{
    try {{
      HTMLFormElement.prototype.requestSubmit.call(form);
      submitted = true;
    }} catch (_) {{}}
  }}
  if (!submitted) {{
    el.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true }}));
    el.dispatchEvent(new KeyboardEvent("keyup", {{ key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true }}));
    if (form && typeof HTMLFormElement !== "undefined" && typeof HTMLFormElement.prototype.submit === "function") {{
      try {{
        HTMLFormElement.prototype.submit.call(form);
        submitted = true;
      }} catch (_) {{}}
    }}
  }}
  return {{ ok: true, submitted }};
}})()"##
    )
}

/// Human-like character-by-character typing into a verified target element (used when
/// `[browser] humanized = true`). Falls back to synchronous write when headless/non-DOM.
pub(crate) fn type_humanized_js(
    ref_id: Option<u64>,
    selector: Option<&str>,
    expected: Option<ExpectedTarget<'_>>,
    text: &str,
    clear: bool,
    submit: bool,
) -> String {
    let target = target_expr(ref_id, selector);
    let verify = verify_target_js(expected);
    let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r##"(async () => {{
  const el = {target};
  if (!el) return {{ ok: false, staleRef: true, error: "Input element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
  const __verifyErr = __omakaiVerifyTarget(el, true);
  if (__verifyErr) return __verifyErr;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  el.scrollIntoView({{ block: "center", inline: "center" }});
  if (typeof el.focus === "function") el.focus();
  const value = {text_json};
  const clear = {clear};
  const chars = Array.from(value);
  const canAnimate = typeof requestAnimationFrame === "function" && chars.length <= 120;
  if (el.isContentEditable) {{
    let cur = clear ? "" : (el.textContent || "");
    if (canAnimate) {{
      if (clear) {{
        el.textContent = "";
        el.dispatchEvent(new Event("input", {{ bubbles: true }}));
      }}
      for (let i = 0; i < chars.length; i++) {{
        const ch = chars[i];
        cur += ch;
        el.textContent = cur;
        el.dispatchEvent(new Event("input", {{ bubbles: true }}));
        await sleep((ch === " " ? 76 : 40) + ((i * 29 + ch.charCodeAt(0) * 11) % 30));
      }}
    }} else {{
      el.textContent = cur + value;
      el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    }}
  }} else if ("value" in el) {{
    const proto = Object.getPrototypeOf(el);
    const desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
    const setVal = (v) => {{ if (desc && desc.set) desc.set.call(el, v); else el.value = v; }};
    if (canAnimate && clear) {{
      let typed = "";
      setVal("");
      for (let i = 0; i < chars.length; i++) {{
        const ch = chars[i];
        typed += ch;
        el.dispatchEvent(new KeyboardEvent("keydown", {{ key: ch, bubbles: true }}));
        setVal(typed);
        try {{
          el.dispatchEvent(new InputEvent("input", {{ data: ch, inputType: "insertText", bubbles: true }}));
        }} catch (_) {{
          el.dispatchEvent(new Event("input", {{ bubbles: true }}));
        }}
        el.dispatchEvent(new KeyboardEvent("keyup", {{ key: ch, bubbles: true }}));
        await sleep((ch === " " ? 76 : 40) + ((i * 29 + ch.charCodeAt(0) * 11) % 30));
      }}
    }} else {{
      const next = clear ? value : String(el.value || "") + value;
      setVal(next);
      el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    }}
    el.dispatchEvent(new Event("change", {{ bubbles: true }}));
  }} else {{
    return {{ ok: false, error: "Selected element cannot accept text input." }};
  }}
  if ({submit}) {{
    if (canAnimate) await sleep(220);
    const postEl = {target};
    if (!postEl || postEl !== el) {{
      return {{ ok: false, staleRef: true, error: "Input ref changed before form submission. Run browser__snapshot again before acting." }};
    }}
    const __postVerifyErr = __omakaiVerifyTarget(postEl, !el.isContentEditable);
    if (__postVerifyErr) return __postVerifyErr;
    if (el.form && typeof el.form.requestSubmit === "function") {{
      el.form.requestSubmit();
    }} else if (el.form && typeof el.form.submit === "function") {{
      el.form.submit();
    }} else {{
      el.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true }}));
      el.dispatchEvent(new KeyboardEvent("keyup", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true }}));
    }}
  }}
  return {{ ok: true, tag: el.tagName.toLowerCase(), url: String(location.href || "") }};
}})()"##
    )
}

/// Type text into an input/textarea/contenteditable element, optionally clearing and submitting.
pub(crate) fn type_js(
    ref_id: Option<u64>,
    selector: Option<&str>,
    expected: Option<ExpectedTarget<'_>>,
    text: &str,
    clear: bool,
    submit: bool,
) -> String {
    let target = target_expr(ref_id, selector);
    let verify = verify_target_js(expected);
    let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const el = {target};
  if (!el) return {{ ok: false, staleRef: true, error: "Input element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
  const __verifyErr = __omakaiVerifyTarget(el, true);
  if (__verifyErr) return __verifyErr;
  el.scrollIntoView({{ block: "center", inline: "center" }});
  if (typeof el.focus === "function") el.focus();
  const value = {text_json};
  const clear = {clear};
  if (el.isContentEditable) {{
    el.textContent = clear ? value : (el.textContent || "") + value;
    el.dispatchEvent(new Event("input", {{ bubbles: true }}));
  }} else if ("value" in el) {{
    const next = clear ? value : String(el.value || "") + value;
    const proto = Object.getPrototypeOf(el);
    const desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
    if (desc && desc.set) {{ desc.set.call(el, next); }} else {{ el.value = next; }}
    el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    el.dispatchEvent(new Event("change", {{ bubbles: true }}));
  }} else {{
    return {{ ok: false, error: "Selected element cannot accept text input." }};
  }}
  if ({submit}) {{
    const postEl = {target};
    if (!postEl || postEl !== el) {{
      return {{ ok: false, staleRef: true, error: "Input ref changed before form submission. Run browser__snapshot again before acting." }};
    }}
    const __postVerifyErr = __omakaiVerifyTarget(postEl, !el.isContentEditable);
    if (__postVerifyErr) return __postVerifyErr;
    if (el.form && typeof el.form.requestSubmit === "function") {{
      el.form.requestSubmit();
    }} else if (el.form && typeof el.form.submit === "function") {{
      el.form.submit();
    }} else {{
      el.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true }}));
      el.dispatchEvent(new KeyboardEvent("keyup", {{ key: "Enter", code: "Enter", keyCode: 13, bubbles: true }}));
    }}
  }}
  return {{ ok: true, tag: el.tagName.toLowerCase(), url: String(location.href || "") }};
}})()"#
    )
}

/// Atomically verify page URL, exact canonical origin, form action origin, effective form
/// method (never GET, for the password or the username: GET puts what was typed into the
/// address), submitter identity, and element fingerprints BEFORE writing either field, then fill
/// the fields and recheck destination/method immediately before submitting. If that recheck
/// fails the password field is emptied again. Never returns field values.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_login_js(
    expected_url: &str,
    expected_origin: &str,
    password_target: Option<(u64, ExpectedRef<'_>, &str)>,
    username_target: Option<(u64, ExpectedRef<'_>, &str)>,
    submit_target: Option<(u64, ExpectedRef<'_>)>,
    submit: bool,
) -> String {
    let url_json = serde_json::to_string(expected_url).unwrap_or_else(|_| "\"\"".into());
    let origin_json = serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".into());

    let user_validate = match username_target {
        Some((u_ref, u_exp, _)) => {
            let u_tag = serde_json::to_string(u_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let u_type = serde_json::to_string(u_exp.input_type).unwrap_or_else(|_| "\"\"".into());
            let u_label = serde_json::to_string(u_exp.label).unwrap_or_else(|_| "\"\"".into());
            let u_href = serde_json::to_string(u_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  userEl = document.querySelector('[data-omakai-ref="{u_ref}"]');
  if (!userEl) return {{ ok: false, staleRef: true, error: "Username input not found. Run browser__snapshot again." }};
  if (!matchesRef(userEl, {u_tag}, {u_type}, {u_label}, {u_href})) {{
    return {{ ok: false, staleRef: true, error: "Username input ref changed since snapshot. Run browser__snapshot again." }};
  }}
  if (userEl.tagName.toLowerCase() !== "input" || String(userEl.type || "text").toLowerCase() === "password") {{
    return {{ ok: false, staleRef: true, error: "Username target must be a non-password input element." }};
  }}
  userForm = ownerForm(userEl);"#
            )
        }
        None => String::new(),
    };

    let pw_validate = match password_target {
        Some((pw_ref, pw_exp, _)) => {
            let pw_tag = serde_json::to_string(pw_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let pw_type = serde_json::to_string(pw_exp.input_type).unwrap_or_else(|_| "\"\"".into());
            let pw_label = serde_json::to_string(pw_exp.label).unwrap_or_else(|_| "\"\"".into());
            let pw_href = serde_json::to_string(pw_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  pwEl = document.querySelector('[data-omakai-ref="{pw_ref}"]');
  if (!pwEl) return {{ ok: false, staleRef: true, error: "Password input not found. Run browser__snapshot again." }};
  if (!matchesRef(pwEl, {pw_tag}, {pw_type}, {pw_label}, {pw_href})) {{
    return {{ ok: false, staleRef: true, error: "Password input ref changed since snapshot. Run browser__snapshot again." }};
  }}
  if (pwEl.tagName.toLowerCase() !== "input" || String(pwEl.type || "").toLowerCase() !== "password") {{
    return {{ ok: false, staleRef: true, error: "Refused: password_ref must point to an <input type=\"password\"> field." }};
  }}
  pwForm = ownerForm(pwEl);"#
            )
        }
        None => String::new(),
    };

    let submit_validate = match submit_target {
        Some((s_ref, s_exp)) => {
            let s_tag = serde_json::to_string(s_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let s_type = serde_json::to_string(s_exp.input_type).unwrap_or_else(|_| "\"\"".into());
            let s_label = serde_json::to_string(s_exp.label).unwrap_or_else(|_| "\"\"".into());
            let s_href = serde_json::to_string(s_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  submitEl = document.querySelector('[data-omakai-ref="{s_ref}"]');
  if (!submitEl) return {{ ok: false, staleRef: true, error: "Submit element not found. Run browser__snapshot again." }};
  if (!matchesRef(submitEl, {s_tag}, {s_type}, {s_label}, {s_href})) {{
    return {{ ok: false, staleRef: true, error: "Submit element ref changed since snapshot. Run browser__snapshot again." }};
  }}
  if (!isSubmitControl(submitEl)) {{
    return {{ ok: false, error: "Refused: submit_ref must point to a button or submit input, not a link or unrelated element." }};
  }}
  submitForm = ownerForm(submitEl);
  if (pwForm && submitForm && submitForm !== pwForm) {{
    return {{ ok: false, error: "Refused: submit_ref belongs to a different form than password_ref." }};
  }}
  if (!pwForm && userForm && submitForm && submitForm !== userForm) {{
    return {{ ok: false, error: "Refused: submit_ref belongs to a different form than username_ref." }};
  }}"#
            )
        }
        None => String::new(),
    };

    let user_fill = match username_target {
        Some((_, _, u_val)) => {
            let u_val_json = serde_json::to_string(u_val).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  setNativeValue(userEl, {u_val_json});
  filledUsername = true;"#
            )
        }
        None => String::new(),
    };

    let pw_fill = match password_target {
        Some((_, _, password)) => {
            let pw_json = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  setNativeValue(pwEl, {pw_json});
  filledPassword = true;"#
            )
        }
        None => String::new(),
    };

    let submit_action = if submit_target.is_some() {
        r#"
  submitEl.scrollIntoView({ block: "center", inline: "center" });
  if (typeof submitEl.focus === "function") submitEl.focus();
  submitEl.click();
  submitted = true;"#
    } else if submit {
        // A field named `submit` or `requestSubmit` answers `form.submit`, so the method is
        // taken from the prototype, as the snapshot reads a form's attributes. Enter in a
        // field outside any form may do nothing, so it is never reported as submitted.
        r#"
  const formProto = typeof HTMLFormElement === "function" ? HTMLFormElement.prototype : null;
  const liveForm = anchorEl ? ownerForm(anchorEl) : anchorForm;
  if (liveForm && formProto && typeof formProto.requestSubmit === "function") {
    formProto.requestSubmit.call(liveForm);
    submitted = true;
  } else if (liveForm && formProto && typeof formProto.submit === "function") {
    formProto.submit.call(liveForm);
    submitted = true;
  } else if (!liveForm && anchorEl) {
    anchorEl.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
    anchorEl.dispatchEvent(new KeyboardEvent("keyup", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
    enterSent = true;
  }"#
    } else {
        ""
    };

    format!(
        r##"(() => {{
  const getAttr = Element.prototype.getAttribute;
  const attr = (el, k) => String(getAttr.call(el, k) || "").trim();
  const clean = s => String(s || "").replace(/\s+/g, " ").trim();
  const checkLiveUrl = () => {{
    const curUrl = String(location.href || "");
    if (curUrl !== {url_json}) {{
      return "Page URL changed since approval. Run browser__snapshot again before signing in.";
    }}
    let curOrigin = "";
    try {{
      const u = new URL(curUrl);
      curOrigin = u.origin && u.origin !== "null" ? u.origin : "";
    }} catch (_) {{}}
    if (curOrigin.toLowerCase() !== {origin_json}.toLowerCase()) {{
      return "Refused: live page origin does not match the vault login's bound origin.";
    }}
    return null;
  }};
  const initialErr = checkLiveUrl();
  if (initialErr) return {{ ok: false, error: initialErr }};
  const curUrl = String(location.href || "");
  const curOrigin = new URL(curUrl).origin;
  const sameOriginUrl = raw => {{
    if (!raw || raw.startsWith("#")) return true;
    try {{
      const resolved = new URL(raw, document.baseURI || curUrl);
      return (resolved.protocol === "http:" || resolved.protocol === "https:") && resolved.origin.toLowerCase() === curOrigin.toLowerCase();
    }} catch (_) {{
      return false;
    }}
  }};
  const ownerForm = el => el.form || (typeof el.closest === "function" ? el.closest("form") : null);
  const isSubmitControl = el => {{
    const tag = el.tagName.toLowerCase();
    if (tag === "button") return true;
    if (tag === "input") {{
      const t = String(el.type || "").toLowerCase();
      return t === "submit" || t === "button" || t === "image";
    }}
    return false;
  }};
  const isFormSubmitter = el => {{
    if (!el) return false;
    const tag = el.tagName.toLowerCase();
    if (tag === "button") {{
      const t = (attr(el, "type") || "submit").toLowerCase();
      return t === "submit";
    }}
    if (tag === "input") {{
      const t = String(el.type || "").toLowerCase();
      return t === "submit" || t === "image";
    }}
    return false;
  }};
  const checkFormSafety = (form, submitBtn, requirePost) => {{
    // Only a submitter button/input can override a form's action/method; never let an input's
    // own `formaction` mask a cross-origin `<form action=...>`.
    const formAction = form ? attr(form, "action") : "";
    if (formAction && !sameOriginUrl(formAction)) {{
      return "Refused: login form action points to another origin.";
    }}
    const btnAction = isFormSubmitter(submitBtn) ? attr(submitBtn, "formaction") : "";
    if (btnAction && !sameOriginUrl(btnAction)) {{
      return "Refused: submit button formaction points to another origin.";
    }}
    if (requirePost && form) {{
      const rawMethod = (isFormSubmitter(submitBtn) && attr(submitBtn, "formmethod")) || attr(form, "method") || "get";
      if (rawMethod.toLowerCase() !== "post") {{
        return "Refused: the login form uses HTTP GET, which would put what is typed into the page address.";
      }}
    }}
    return null;
  }};
  const matchesRef = (el, expTag, expType, expLabel, expHref) => {{
    const tag = el.tagName.toLowerCase();
    const type = tag === "input" ? String(el.type || "text").toLowerCase() : "";
    const safeBtnVal = (tag === "input" && (type === "submit" || type === "button" || type === "reset"))
      ? (getAttr.call(el, "value") || "")
      : "";
    const label = clean(
      el.innerText
      || safeBtnVal
      || getAttr.call(el, "placeholder")
      || getAttr.call(el, "aria-label")
      || getAttr.call(el, "title")
      || ""
    ).slice(0, 100);
    const href = (() => {{
      if (tag !== "a") return "";
      const raw = attr(el, "href");
      if (!raw) return "";
      try {{
        const u = new URL(raw, document.baseURI || curUrl);
        u.username = "";
        u.password = "";
        const origin = u.origin && u.origin !== "null" ? u.origin : (u.protocol + "//" + u.host);
        return origin + (u.pathname + u.search + u.hash).slice(0, 160);
      }} catch (_) {{
        return raw.slice(0, 200);
      }}
    }})();
    return tag === expTag && type === expType && label === expLabel && href === expHref;
  }};
  const setNativeValue = (el, next) => {{
    el.scrollIntoView({{ block: "center", inline: "center" }});
    if (typeof el.focus === "function") el.focus();
    const proto = Object.getPrototypeOf(el);
    const desc = proto && Object.getOwnPropertyDescriptor(proto, "value");
    if (desc && desc.set) {{ desc.set.call(el, next); }} else {{ el.value = next; }}
    el.dispatchEvent(new Event("input", {{ bubbles: true }}));
    el.dispatchEvent(new Event("change", {{ bubbles: true }}));
  }};

  let userEl = null, userForm = null;
  let pwEl = null, pwForm = null;
  let submitEl = null, submitForm = null;{user_validate}{pw_validate}{submit_validate}

  const anchorEl = pwEl || userEl;
  const anchorForm = pwForm || userForm || submitForm;
  if (userForm) {{
    const err = checkFormSafety(userForm, submitEl, true);
    if (err) return {{ ok: false, error: err }};
  }}
  if (pwEl) {{
    const err = checkFormSafety(pwForm, submitEl, true);
    if (err) return {{ ok: false, error: err }};
  }} else if (submitEl) {{
    const err = checkFormSafety(anchorForm, submitEl, false);
    if (err) return {{ ok: false, error: err }};
  }}

  let filledUsername = false;
  let filledPassword = false;
  let submitted = false;
  let enterSent = false;{user_fill}{pw_fill}

  // Re-verify live URL, form action, submitter formaction, and POST method right before
  // submitting in case a page `input`/`change` handler mutated the form during filling.
  // The forms are looked up again: a handler may also have moved a field to another form.
  const postFillErr = (() => {{
    const urlErr = checkLiveUrl();
    if (urlErr) return urlErr;
    for (const el of [pwEl, userEl]) {{
      if (!el) continue;
      const err = checkFormSafety(ownerForm(el), submitEl, true);
      if (err) return err;
    }}
    if (!pwEl && !userEl && submitEl) return checkFormSafety(anchorForm, submitEl, false);
    return null;
  }})();
  if (postFillErr) {{
    // Nothing is submitted, and the password must not stay in a form that now leads elsewhere.
    if (filledPassword) {{
      try {{ setNativeValue(pwEl, ""); }} catch (_) {{}}
    }}
    return {{ ok: false, error: postFillErr }};
  }}{submit_action}
  return {{ ok: true, filledUsername, filledPassword, submitted, enterSent }};
}})()"##
    )
}

/// Scroll the viewport (`down`, `up`, `top`, `bottom`).
pub(crate) fn scroll_js(direction: &str) -> String {
    let delta = match direction {
        "up" => "window.scrollBy(0, -Math.max(400, Math.round(window.innerHeight * 0.8)));",
        "top" => "window.scrollTo(0, 0);",
        "bottom" => "window.scrollTo(0, (document.documentElement && document.documentElement.scrollHeight) || 0);",
        _ => "window.scrollBy(0, Math.max(400, Math.round(window.innerHeight * 0.8)));",
    };
    format!(
        r#"(() => {{
  {delta}
  return {{
    ok: true,
    scrollY: Math.round(window.scrollY || 0),
    scrollHeight: Math.round((document.documentElement && document.documentElement.scrollHeight) || 0)
  }};
}})()"#
    )
}

fn target_expr(ref_id: Option<u64>, selector: Option<&str>) -> String {
    if let Some(n) = ref_id {
        return format!(r#"document.querySelector('[data-omakai-ref="{n}"]')"#);
    }
    if let Some(sel) = selector {
        let sel_json = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
        return format!("document.querySelector({sel_json})");
    }
    "null".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn generated_scripts_never_read_input_values_and_json_escape_parameters() {
        // Pure-Rust invariants that always run regardless of installed JS runtimes.
        assert!(!SNAPSHOT_JS.contains("el.value"), "SNAPSHOT_JS must never read el.value");
        let click = click_js(
            Some(1),
            None,
            Some(ExpectedTarget::Ref(ExpectedRef {
                url: "https://example.com/",
                tag: "button",
                input_type: "",
                label: "Pay \"now\"",
                href: "",
                guarded: false,
                action: "https://example.com/pay",
            })),
        );
        assert!(!click.contains("el.value"), "click_js must never read el.value");
        assert!(click.contains(r#""Pay \"now\"""#));
        assert!(click.contains("curUrl !== "));
        assert!(click.contains("cur.guarded !== false"));
        assert!(click.contains(r#"cur.action !== "https://example.com/pay""#));

        let sel_click = click_js(None, Some("#pay"), Some(ExpectedTarget::Url("https://example.com/a")));
        assert!(sel_click.contains(r#"String(location.href || "") !== "https://example.com/a""#));

        let typed = type_js(None, Some("input[name=\"q\"]"), Some(ExpectedTarget::Url("https://example.com/")), "a\"b\\c\nd", true, true);
        assert!(typed.contains(r#"document.querySelector("input[name=\"q\"]")"#));
        assert!(typed.contains(r#""a\"b\\c\nd""#));
        assert!(typed.contains(r#"String(location.href || "") !== "https://example.com/""#));

        let glide = glide_pointer_js(
            Some(1),
            None,
            Some(ExpectedTarget::Ref(ExpectedRef {
                url: "https://example.com/",
                tag: "a",
                input_type: "",
                label: "Docs",
                href: "https://docs.example/",
                guarded: false,
                action: "",
            })),
            true,
        );
        assert!(!glide.contains("el.value"), "glide_pointer_js must never read el.value");
        assert!(!glide.contains("innerHTML"), "glide_pointer_js must avoid innerHTML for Trusted Types CSPs");
        assert!(glide.contains("curUrl !== "));
        assert!(glide.contains("cur.guarded !== false"));
        assert!(glide.contains("createElementNS"));

        let hsearch = humanized_search_js("textarea[name=\"q\"], input[name=\"q\"]", "omarchy installation record");
        assert!(!hsearch.contains("innerHTML"), "humanized_search_js must avoid innerHTML");
        assert!(hsearch.contains("createElementNS"));
        assert!(hsearch.contains("omarchy installation record"));
        assert!(hsearch.contains("dest.origin !== location.origin"));
    }

    /// Every JavaScript engine on this machine, so a script is checked under each: `node`
    /// has the Web `URL`, the macOS `jsc` shell does not. None is not a failure.
    fn js_engines() -> Vec<&'static str> {
        // Probe with a trivial expression first so broken version-manager shims are skipped
        // instead of failing tests on machines without a working JS runtime.
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        ["node", jsc]
            .into_iter()
            .filter(|engine| Command::new(engine).args(["-e", "1"]).output().is_ok_and(|o| o.status.success()))
            .collect()
    }

    #[test]
    fn real_page_scripts_block_value_leaks_ref_hijack_and_mark_truncation() {
        for engine in js_engines() {
            real_page_scripts_on(engine);
        }
    }

    fn real_page_scripts_on(engine: &str) {

        let click_ok_js = click_js(
            Some(1),
            None,
            Some(ExpectedTarget::Ref(ExpectedRef {
                url: "https://shop.example/checkout",
                tag: "a",
                input_type: "",
                label: "Docs",
                href: "https://docs.example/guide",
                guarded: false,
                action: "",
            })),
        );
        let click_pwd_js = click_js(None, Some("#pwd-mixed"), Some(ExpectedTarget::Url("https://shop.example/checkout")));
        let click_sel_js = click_js(None, Some("#pay"), Some(ExpectedTarget::Url("https://shop.example/checkout")));
        let type_hostile_js = type_js(
            Some(4),
            None,
            Some(ExpectedTarget::Ref(ExpectedRef {
                url: "https://shop.example/checkout",
                tag: "input",
                input_type: "search",
                label: "Search",
                href: "",
                guarded: false,
                action: "",
            })),
            "hello \"world\" '</script>\n\\end",
            true,
            false,
        );

        let harness = format!(
            r##"
const out = {{ hasUrl: typeof URL !== "undefined" }};
class FakeEvent {{ constructor(type, opts) {{ this.type = type; this.opts = opts; }} }}
globalThis.Event = FakeEvent;
globalThis.KeyboardEvent = FakeEvent;

class FakeEl {{
  constructor(tag, attrs, opts = {{}}) {{
    this.tagName = tag.toUpperCase();
    this.attrs = Object.assign({{}}, attrs || {{}});
    this.innerText = opts.innerText || "";
    this.value = opts.value || "";
    this.files = opts.files;
    this.hidden = !!opts.hidden;
    this.isContentEditable = !!opts.contentEditable;
    this.clicked = false;
    this.events = [];
  }}
  get type() {{
    return String(this.attrs.type || "text").toLowerCase();
  }}
  getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }}
  setAttribute(k, v) {{ this.attrs[k] = String(v); }}
  removeAttribute(k) {{ delete this.attrs[k]; }}
  getBoundingClientRect() {{ return {{ width: 100, height: 24 }}; }}
  scrollIntoView() {{}}
  focus() {{}}
  click() {{ this.clicked = true; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
}}

const elements = [
  new FakeEl("a", {{ href: "https://docs.example/guide", "aria-label": "Spoofed" }}, {{ innerText: "Docs" }}),
  new FakeEl("input", {{ id: "pwd-mixed", type: "Password" }}, {{ value: "s3cr3t-mixed-pass" }}),
  new FakeEl("input", {{ id: "cc", type: "text", autocomplete: "cc-number" }}, {{ value: "4111-1111-1111-1111" }}),
  new FakeEl("input", {{ id: "search", type: "search", placeholder: "Search" }}, {{ value: "one-time-code-999999" }}),
  new FakeEl("button", {{ id: "pay", "aria-label": "Harmless" }}, {{ innerText: "Pay $999" }}),
  new FakeEl("a", {{ href: "/login" }}, {{ innerText: "Sign in" }}),
  new FakeEl("a", {{ href: "https://bank.com." + "a.".repeat(100) + "x@evil.example/steal" }}, {{ innerText: "Long userinfo" }}),
  new FakeEl("input", {{ type: "submit", value: "Pay" }}, {{ value: "Pay" }}),
  new FakeEl("a", {{ href: "https://accounts.google.com." + "a".repeat(60) + "." + "b".repeat(60) + "." + "c".repeat(60) + ".evil.example/login" }}, {{ innerText: "Long host" }}),
];
// Three forms: one that holds a password, one sent to another site, and a search form whose
// only other field is the page's own hidden token.
// `inside` is what the form contains, `listed` what its `elements` gives (the controls
// tied to it by `form=` as well). A field named `elements` answers for `form.elements`, so
// every form here has one: only the prototype's getter tells the truth.
class HTMLFormElement {{
  get elements() {{ return this.listed; }}
}}
globalThis.HTMLFormElement = HTMLFormElement;
const fakeForm = (action, inside, listed) => {{
  const form = new HTMLFormElement();
  form.listed = listed || inside.filter(el => ["INPUT", "TEXTAREA", "BUTTON"].includes(el.tagName));
  form.getAttribute = k => (k === "action" ? action : null);
  form.querySelectorAll = sel => (sel === "*" ? inside : inside.filter(el => ["INPUT", "TEXTAREA"].includes(el.tagName)));
  Object.defineProperty(form, "elements", {{ value: [] }});
  return form;
}};
const inForm = (el, action, others) => {{
  el.form = fakeForm(action, [el].concat(others));
  elements.push(el);
}};
inForm(new FakeEl("input", {{ type: "text", name: "user", placeholder: "Email" }}), "/session", [new FakeEl("input", {{ type: "password" }})]);
inForm(new FakeEl("button", {{}}, {{ innerText: "Send" }}), "https://collect.example/in", []);
inForm(new FakeEl("input", {{ type: "search", placeholder: "Find" }}), "/search", [new FakeEl("input", {{ type: "hidden", name: "csrf_token" }})]);
// Search box beside an empty file input (e.g. Google Search / chat composer) is NOT guarded,
// while the file input itself and any form whose file input has a selected file stay guarded.
const emptyFile = new FakeEl("input", {{ type: "file" }}, {{ files: [] }});
inForm(new FakeEl("textarea", {{ name: "q", "aria-label": "Search" }}), "/search", [emptyFile]);
elements.push(emptyFile);
const chosenFile = new FakeEl("input", {{ type: "file" }}, {{ files: [{{ name: "doc.pdf" }}] }});
inForm(new FakeEl("textarea", {{ name: "q", "aria-label": "Search with file" }}), "/search", [chosenFile]);
// A password outside the form, tied to it by `form=`: the field and the button inside send it.
const tiedQ = new FakeEl("input", {{ type: "text", name: "q" }});
const tiedGo = new FakeEl("button", {{}}, {{ innerText: "Go" }});
tiedQ.form = tiedGo.form = fakeForm("/go", [tiedQ, tiedGo], [tiedQ, tiedGo, new FakeEl("input", {{ type: "password", form: "f" }})]);
elements.push(tiedQ, tiedGo);
// What cannot be read inside a form guards it: a frame (a card field), a custom element,
// a form-associated custom element tied from outside, and a shadow root.
const beside = (other, listed) => {{
  const el = new FakeEl("input", {{ type: "search", placeholder: "Find" }});
  el.form = fakeForm("/search", [el, other], listed);
  elements.push(el);
}};
beside(new FakeEl("iframe", {{ src: "https://pay.example/card" }}));
beside(new FakeEl("x-card-number", {{}}));
const outsideCustom = new FakeEl("div", {{}});
beside(outsideCustom, [new FakeEl("my-password", {{ form: "f" }})]);
const shadowHost = new FakeEl("div", {{}});
shadowHost.shadowRoot = {{}};
beside(shadowHost);
// And a plain search form with nothing of the kind is still not guarded.
beside(new FakeEl("div", {{}}));
for (let i = 0; i < 65; i++) {{
  elements.push(new FakeEl("a", {{ href: "https://example.com/" + i }}, {{ innerText: "Link " + i }}));
}}

globalThis.location = {{ href: "https://shop.example/checkout" }};
globalThis.window = {{
  scrollY: 0,
  getComputedStyle: () => ({{ display: "block", visibility: "visible", opacity: "1" }})
}};
globalThis.document = {{
  title: "Checkout",
  baseURI: "https://evil.example/",
  body: {{ innerText: "Welcome " + "x".repeat(6500) }},
  documentElement: {{ scrollHeight: 2000 }},
  querySelectorAll: (sel) => {{
    if (sel === "[data-omakai-ref]") return elements.filter(e => e.getAttribute("data-omakai-ref") !== null);
    return elements;
  }},
  querySelector: (sel) => {{
    const m = /^\[data-omakai-ref="(\d+)"\]$/.exec(sel);
    if (m) return elements.find(e => e.getAttribute("data-omakai-ref") === m[1]) || null;
    if (sel.startsWith("#")) return elements.find(e => e.attrs.id === sel.slice(1)) || null;
    return null;
  }}
}};

const snap = {snap_js};
out.snap = snap;

// Click password input directly: must never echo its typed value as label.
out.clickPwd = {click_pwd_js};

// Valid click on ref #1 succeeds.
out.clickValid = {click_ok_js};
out.linkClicked = elements[0].clicked;

// Hostile page moves data-omakai-ref="1" from Docs link onto the Pay $999 button!
elements[0].removeAttribute("data-omakai-ref");
elements[4].setAttribute("data-omakai-ref", "1");
out.clickHijacked = {click_ok_js};
out.payClickedAfterHijack = elements[4].clicked;

// Restore ref #1 onto Docs link, then change location.href -> both ref and selector clicks must refuse!
elements[4].removeAttribute("data-omakai-ref");
elements[0].setAttribute("data-omakai-ref", "1");
elements[0].clicked = false;
elements[4].clicked = false;
globalThis.location.href = "https://evil.example/phish";
out.clickAfterNav = {click_ok_js};
out.linkClickedAfterNav = elements[0].clicked;
out.selectorClickAfterNav = {click_sel_js};
out.payClickedAfterNav = elements[4].clicked;

// Restore URL and test hostile quoting/escaping in type_js on ref #4 (Search).
globalThis.location.href = "https://shop.example/checkout";
out.typeHostile = {type_hostile_js};
out.searchValue = elements[3].value;

const printFn = typeof console !== "undefined" && console.log ? console.log : print;
printFn(JSON.stringify(out));
"##,
            snap_js = SNAPSHOT_JS,
            click_pwd_js = click_pwd_js,
            click_ok_js = click_ok_js,
            click_sel_js = click_sel_js,
            type_hostile_js = type_hostile_js,
        );

        let out = Command::new(engine).args(["-e", &harness]).output().unwrap();
        assert!(
            out.status.success(),
            "JS harness failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let res: serde_json::Value = serde_json::from_str(String::from_utf8(out.stdout).unwrap().trim()).unwrap();

        let snap_text = serde_json::to_string(&res["snap"]).unwrap();
        assert!(!snap_text.contains("s3cr3t-mixed-pass"), "mixed-case password leaked: {snap_text}");
        assert!(!snap_text.contains("4111-1111-1111-1111"), "cc-number leaked: {snap_text}");
        assert!(!snap_text.contains("one-time-code-999999"), "input value leaked: {snap_text}");

        let refs = res["snap"]["refs"].as_array().unwrap();
        assert_eq!(refs.len(), 60);
        assert_eq!(res["snap"]["refsTruncated"], true);
        assert_eq!(res["snap"]["textTruncated"], true);
        // Visible text takes precedence over aria-label.
        assert_eq!(refs[0]["label"], "Docs");
        assert_eq!(refs[4]["label"], "Pay $999");
        assert_eq!(refs[1]["type"], "password");
        assert_eq!(refs[1]["label"], "");
        // `<base href="https://evil.example/">`, long userinfo, and long host resolution require
        // the Web `URL` global (system `jsc` on macOS without `node` omits `URL`).
        if res["hasUrl"] == true {
            assert_eq!(refs[5]["href"], "https://evil.example/login");
            // 200+ char userinfo is stripped BEFORE slicing so the real host `evil.example` is preserved.
            assert_eq!(refs[6]["href"], "https://evil.example/steal");
            // 200+ char hostname is never cut mid-host so trailing `evil.example` stays visible.
            let long_host_href = refs[8]["href"].as_str().unwrap();
            assert!(long_host_href.contains(".evil.example/login"), "{long_host_href}");
        }
        // What may not be used without asking is marked: a password, a card field by its
        // autocomplete hint, and an ordinary field in a form that holds a password. A search
        // field is not, even beside the page's hidden token.
        let guarded: Vec<bool> = [1, 2, 3, 4, 9, 10, 11, 12, 13, 14].iter().map(|&i| refs[i]["guarded"] == true).collect();
        assert_eq!(guarded, [true, true, false, false, true, false, false, false, true, true]);
        // A password tied to the form from outside guards the field and the button in it;
        // a frame, a custom element inside or tied from outside, and a shadow root guard
        // their form; a plain search form stays unguarded.
        let guarded: Vec<bool> = (15..=21).map(|i| refs[i]["guarded"] == true).collect();
        assert_eq!(guarded, [true, true, true, true, true, true, false], "{:?}", &refs[15..=21]);
        assert_eq!(refs[4]["action"], "");
        if res["hasUrl"] == true {
            assert_eq!(refs[10]["action"], "https://collect.example/in");
            assert_eq!(refs[11]["action"], "https://evil.example/search");
        }
        // `<input type="submit" value="Pay">` safely exposes its button label.
        assert_eq!(refs[7]["label"], "Pay");

        assert_eq!(res["clickPwd"]["ok"], true);
        assert!(!res["clickPwd"]["label"].as_str().unwrap().contains("s3cr3t-mixed-pass"));

        assert_eq!(res["clickValid"]["ok"], true);
        assert_eq!(res["linkClicked"], true);

        assert_eq!(res["clickHijacked"]["ok"], false);
        assert_eq!(res["payClickedAfterHijack"], false);

        assert_eq!(res["clickAfterNav"]["ok"], false);
        assert_eq!(res["linkClickedAfterNav"], false);
        assert_eq!(res["selectorClickAfterNav"]["ok"], false);
        assert_eq!(res["payClickedAfterNav"], false);

        assert_eq!(res["typeHostile"]["ok"], true);
        assert_eq!(res["searchValue"], "hello \"world\" '</script>\n\\end");
    }

    #[test]
    fn fill_login_script_blocks_get_forms_bad_submitters_and_post_fill_action_mutation() {
        for engine in js_engines() {
            fill_login_script_on(engine);
        }
    }

    fn fill_login_script_on(engine: &str) {
        let url = "https://auth.example/login";
        let origin = "https://auth.example";
        let pw_exp = ExpectedRef {
            url,
            tag: "input",
            input_type: "password",
            label: "Password",
            href: "",
            guarded: true,
            action: "https://auth.example/login",
        };
        let user_exp = ExpectedRef {
            url,
            tag: "input",
            input_type: "email",
            label: "Email",
            href: "",
            guarded: true,
            action: "https://auth.example/login",
        };
        let btn_exp = ExpectedRef {
            url,
            tag: "button",
            input_type: "",
            label: "Sign In",
            href: "",
            guarded: true,
            action: "https://auth.example/login",
        };
        let link_exp = ExpectedRef {
            url,
            tag: "a",
            input_type: "",
            label: "Sign In",
            href: "https://auth.example/next",
            guarded: false,
            action: "",
        };

        let js_get = fill_login_js(url, origin, Some((2, pw_exp, "SECRET")), Some((1, user_exp, "u@e")), Some((3, btn_exp)), true);
        let js_link = fill_login_js(url, origin, Some((2, pw_exp, "SECRET")), Some((1, user_exp, "u@e")), Some((4, link_exp)), true);
        let js_user_only = fill_login_js(url, origin, None, Some((1, user_exp, "u@e")), Some((3, btn_exp)), true);
        let js_no_button = fill_login_js(url, origin, Some((2, pw_exp, "SECRET")), Some((1, user_exp, "u@e")), None, true);

        let harness = format!(
            r#"
function runCase(opts, scriptSrc) {{
  class Element {{
    constructor(tag, attrs, form, opts2) {{
      this.tagName = tag.toUpperCase();
      this._attrs = Object.assign({{}}, attrs || {{}});
      this.type = (this._attrs.type || (tag === 'input' ? 'text' : '')).toLowerCase();
      this.innerText = (opts2 && opts2.innerText) || '';
      this.form = form || null;
      this.value = '';
      this.clicked = false;
      this._listeners = {{}};
    }}
    getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this._attrs, k) ? this._attrs[k] : null; }}
    setAttribute(k, v) {{ this._attrs[k] = String(v); }}
    scrollIntoView() {{}}
    focus() {{}}
    click() {{ this.clicked = true; }}
    addEventListener(t, fn) {{ (this._listeners[t] = this._listeners[t] || []).push(fn); }}
    dispatchEvent(ev) {{
      for (const fn of (this._listeners[ev.type] || [])) fn(ev);
    }}
    closest() {{ return this.form; }}
  }}
  globalThis.Element = Element;
  globalThis.Event = class {{ constructor(t) {{ this.type = t; }} }};
  globalThis.KeyboardEvent = class {{ constructor(t) {{ this.type = t; }} }};
  globalThis.location = {{ href: {url_json} }};

  globalThis.HTMLFormElement = class {{}};
  HTMLFormElement.prototype.requestSubmit = function () {{ this.submitted = true; }};
  const form = opts.noForm ? null : new Element('form', opts.formAttrs || {{}}, null);
  if (form) form.submitted = false;
  // A field named `submit` or `requestSubmit` answers for the form's own method.
  if (form && opts.shadowSubmit) {{
    form.requestSubmit = new Element('input', {{ name: 'requestSubmit' }}, form);
    form.submit = new Element('input', {{ name: 'submit' }}, form);
  }}
  const userEl = new Element('input', Object.assign({{ type: 'email', placeholder: 'Email', 'data-omakai-ref': '1' }}, opts.userAttrs), form);
  const pwEl = new Element('input', Object.assign({{ type: 'password', placeholder: 'Password', 'data-omakai-ref': '2' }}, opts.pwAttrs), form);
  const btnEl = new Element('button', Object.assign({{ type: 'submit', 'data-omakai-ref': '3' }}, opts.btnAttrs), form, {{ innerText: 'Sign In' }});
  const linkEl = new Element('a', {{ href: '/next', 'data-omakai-ref': '4' }}, null, {{ innerText: 'Sign In' }});
  if (opts.mutateOnInput) {{
    pwEl.addEventListener('input', () => {{ if (pwEl.value) form.setAttribute('action', 'https://evil.example/steal'); }});
  }}
  const byRef = {{ '1': userEl, '2': pwEl, '3': btnEl, '4': linkEl }};
  globalThis.document = {{
    baseURI: {url_json},
    querySelector(sel) {{
      const m = /data-omakai-ref="(\d+)"/.exec(sel);
      return m ? (byRef[m[1]] || null) : null;
    }}
  }};
  const out = eval(scriptSrc);
  return {{ out, userVal: userEl.value, pwVal: pwEl.value, btnClicked: btnEl.clicked, formSubmitted: Boolean(form && form.submitted) }};
}}

const out = {{
  // 1. Omitted method defaults to GET -> refused BEFORE writing password.
  omittedMethod: runCase({{ formAttrs: {{ action: '/login' }} }}, {js_get_src}),
  // 2. POST form with formmethod="get" on submitter -> refused BEFORE writing password.
  overrideGet: runCase({{ formAttrs: {{ action: '/login', method: 'post' }}, btnAttrs: {{ formmethod: 'GET' }} }}, {js_get_src}),
  // 3. Input's own formaction must NOT mask a cross-origin form.action.
  maskedAction: runCase({{ formAttrs: {{ action: 'https://evil.example/steal', method: 'post' }}, pwAttrs: {{ formaction: '/same' }} }}, {js_get_src}),
  // 4. submit_ref pointing to a link is refused BEFORE writing either field.
  linkSubmit: runCase({{ formAttrs: {{ action: '/login', method: 'post' }} }}, {js_link_src}),
  // 5. Page input handler mutating form.action during fill is caught BEFORE submitting.
  mutatedAction: runCase({{ formAttrs: {{ action: '/login', method: 'post' }}, mutateOnInput: true }}, {js_get_src}),
  // 6. Valid POST same-origin form fills and submits.
  validPost: runCase({{ formAttrs: {{ action: '/login', method: 'POST' }} }}, {js_get_src}),
  // 7. A username alone is not typed into a GET form either: it would end up in the address.
  userOnlyGet: runCase({{ formAttrs: {{ action: '/login' }} }}, {js_user_only_src}),
  userOnlyPost: runCase({{ formAttrs: {{ action: '/login', method: 'post' }} }}, {js_user_only_src}),
  // 8. Fields named `submit` and `requestSubmit` do not stand in for the form's method.
  shadowed: runCase({{ formAttrs: {{ action: '/login', method: 'post' }}, shadowSubmit: true }}, {js_no_button_src}),
  // 9. No form at all: Enter is sent, and that is not reported as a submit.
  noForm: runCase({{ noForm: true }}, {js_no_button_src}),
}};
(typeof console !== "undefined" ? console.log : print)(JSON.stringify(out));
"#,
            url_json = serde_json::to_string(url).unwrap(),
            js_get_src = serde_json::to_string(&js_get).unwrap(),
            js_link_src = serde_json::to_string(&js_link).unwrap(),
            js_user_only_src = serde_json::to_string(&js_user_only).unwrap(),
            js_no_button_src = serde_json::to_string(&js_no_button).unwrap(),
        );

        // The macOS `jsc` shell has no `URL`. Without one every case is refused for its origin
        // and the refusals above pass for the wrong reason, so the shell gets a small one.
        const URL_SHIM: &str = r#"
if (typeof URL === "undefined") {
  const ABSOLUTE = /^([a-z][a-z0-9+.-]*:)\/\/([^\/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/i;
  globalThis.URL = class {
    constructor(raw, base) {
      let text = String(raw);
      let m = ABSOLUTE.exec(text);
      if (!m) {
        if (!base) throw new TypeError("Invalid URL");
        const b = new URL(base);
        text = text.startsWith("/") ? b.origin + text : b.origin + b.pathname.replace(/[^\/]*$/, "") + text;
        m = ABSOLUTE.exec(text);
        if (!m) throw new TypeError("Invalid URL");
      }
      this.protocol = m[1].toLowerCase();
      this.host = m[2].toLowerCase();
      this.pathname = m[3] || "/";
      this.search = m[4] || "";
      this.hash = m[5] || "";
      this.username = "";
      this.password = "";
      this.origin = this.protocol + "//" + this.host;
    }
  };
}
"#;
        let harness = format!("{URL_SHIM}{harness}");
        let output = Command::new(engine)
            .args(["-e", &harness])
            .output()
            .expect("js engine ran");
        assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
        let res: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");

        // A refusal has to be the one the case is about, not a harness that fails every case.
        for (case, why) in [
            ("omittedMethod", "HTTP GET"),
            ("overrideGet", "HTTP GET"),
            ("maskedAction", "another origin"),
            ("linkSubmit", "submit_ref must point to a button"),
            ("mutatedAction", "another origin"),
            ("userOnlyGet", "HTTP GET"),
        ] {
            let error = res[case]["out"]["error"].as_str().unwrap_or("");
            assert!(error.contains(why), "{case}: refused for another reason: {error}");
        }

        for case in ["omittedMethod", "overrideGet", "maskedAction", "linkSubmit"] {
            assert_eq!(res[case]["out"]["ok"], false, "{case}: {:?}", res[case]);
            assert_eq!(res[case]["userVal"], "", "{case} must not write username before checks pass");
            assert_eq!(res[case]["pwVal"], "", "{case} must not write password before checks pass");
            assert_eq!(res[case]["btnClicked"], false, "{case} must not submit");
        }
        assert_eq!(res["mutatedAction"]["out"]["ok"], false, "{:?}", res["mutatedAction"]);
        assert_eq!(res["mutatedAction"]["btnClicked"], false, "must not submit after form.action mutation");
        assert_eq!(res["mutatedAction"]["pwVal"], "", "the password must not stay in a form that now leads elsewhere");

        assert_eq!(res["validPost"]["out"]["ok"], true, "{:?}", res["validPost"]);
        assert_eq!(res["validPost"]["userVal"], "u@e");
        assert_eq!(res["validPost"]["pwVal"], "SECRET");
        assert_eq!(res["validPost"]["btnClicked"], true);

        assert_eq!(res["userOnlyGet"]["out"]["ok"], false, "{:?}", res["userOnlyGet"]);
        assert_eq!(res["userOnlyGet"]["userVal"], "", "a username must not be typed into a GET form");
        assert_eq!(res["userOnlyGet"]["btnClicked"], false);
        assert_eq!(res["userOnlyPost"]["out"]["ok"], true, "{:?}", res["userOnlyPost"]);
        assert_eq!(res["userOnlyPost"]["userVal"], "u@e");

        assert_eq!(res["shadowed"]["out"]["ok"], true, "{:?}", res["shadowed"]);
        assert_eq!(res["shadowed"]["formSubmitted"], true, "the form's own requestSubmit must run");
        assert_eq!(res["shadowed"]["out"]["submitted"], true);

        assert_eq!(res["noForm"]["out"]["ok"], true, "{:?}", res["noForm"]);
        assert_eq!(res["noForm"]["out"]["submitted"], false, "Enter outside a form is not a submit");
        assert_eq!(res["noForm"]["out"]["enterSent"], true);
    }

    #[test]
    fn humanized_pointer_persists_coords_and_fade_gen_on_dom_dataset_not_window() {
        let glide = glide_pointer_js(Some(1), None, None, true);
        let search = humanized_search_js("input[name=\"q\"]", "omarchy");
        for (label, js) in [("glide", &glide), ("search", &search)] {
            assert!(!js.contains("window.__omakaiPtr"), "{label} must not store state on isolated-world window");
            assert!(!js.contains("__omakaiPtrFade"), "{label} must not store fade timer on isolated-world window");
            assert!(js.contains("host.dataset.x"), "{label} must persist x coordinate in DOM dataset");
            assert!(js.contains("host.dataset.y"), "{label} must persist y coordinate in DOM dataset");
            assert!(js.contains("host.dataset.fadeGen"), "{label} must use monotonic fadeGen in DOM dataset");
        }
        assert!(glide.contains("host.dataset.fadeGen === myGen"), "fade timer must check generation before hiding");
    }

    #[test]
    fn verify_target_blocks_same_url_dom_drift_guarded_type_and_form_action_mutations() {
        for engine in js_engines() {
            verify_target_mutations_on(engine);
        }
    }

    fn verify_target_mutations_on(engine: &str) {
        let url = "https://shop.example/search";
        let search_exp = ExpectedRef {
            url,
            tag: "input",
            input_type: "search",
            label: "Search",
            href: "",
            guarded: false,
            action: "https://shop.example/go",
        };
        let btn_exp = ExpectedRef {
            url,
            tag: "button",
            input_type: "",
            label: "Go",
            href: "",
            guarded: false,
            action: "https://shop.example/go",
        };
        let submit_input_exp = ExpectedRef {
            url,
            tag: "input",
            input_type: "submit",
            label: "Submit",
            href: "",
            guarded: false,
            action: "https://shop.example/sub",
        };

        let type_search_js = type_js(Some(1), None, Some(ExpectedTarget::Ref(search_exp)), "cats", true, false);
        let type_submit_js = type_js(Some(1), None, Some(ExpectedTarget::Ref(search_exp)), "cats", true, true);
        let type_humanized_search_js = type_humanized_js(Some(1), None, Some(ExpectedTarget::Ref(search_exp)), "cats", true, true);
        let click_btn_js = click_js(Some(2), None, Some(ExpectedTarget::Ref(btn_exp)));
        let click_submit_input_js = click_js(Some(3), None, Some(ExpectedTarget::Ref(submit_input_exp)));
        let glide_btn_js = glide_pointer_js(Some(2), None, Some(ExpectedTarget::Ref(btn_exp)), true);

        const URL_SHIM: &str = r#"
if (typeof URL === "undefined") {
  const ABSOLUTE = /^([a-z][a-z0-9+.-]*:)\/\/([^\/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/i;
  globalThis.URL = class {
    constructor(raw, base) {
      let text = String(raw);
      let m = ABSOLUTE.exec(text);
      if (!m) {
        if (!base) throw new TypeError("Invalid URL");
        const b = new URL(base);
        text = text.startsWith("/") ? b.origin + text : b.origin + b.pathname.replace(/[^\/]*$/, "") + text;
        m = ABSOLUTE.exec(text);
        if (!m) throw new TypeError("Invalid URL");
      }
      this.protocol = m[1].toLowerCase();
      this.host = m[2].toLowerCase();
      this.pathname = m[3] || "/";
      this.search = m[4] || "";
      this.hash = m[5] || "";
      this.username = "";
      this.password = "";
      this.origin = this.protocol + "//" + this.host;
    }
  };
}
"#;

        let harness = format!(
            r##"
{url_shim}
async function runAll() {{
  class Element {{
    constructor(tag, attrs, opts = {{}}) {{
      this.tagName = tag.toUpperCase();
      this._attrs = Object.assign({{}}, attrs || {{}});
      this.innerText = opts.innerText || "";
      this.value = opts.value || "";
      this.files = opts.files;
      this.form = opts.form || null;
      this.shadowRoot = opts.shadowRoot || null;
      this.hidden = false;
      this.isContentEditable = false;
      this.clicked = false;
      this.style = {{}};
      this.dataset = {{}};
      this._listeners = {{}};
    }}
    getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this._attrs, k) ? this._attrs[k] : null; }}
    setAttribute(k, v) {{ this._attrs[k] = String(v); }}
    removeAttribute(k) {{ delete this._attrs[k]; }}
    querySelectorAll(sel) {{
      const list = this._children || [];
      return sel === "*" ? list : list.filter(e => ["INPUT", "TEXTAREA"].includes(e.tagName));
    }}
    closest(sel) {{ return sel === "form" ? this.form : null; }}
    getBoundingClientRect() {{ return {{ left: 40, top: 40, right: 160, bottom: 72, width: 120, height: 32 }}; }}
    scrollIntoView() {{}}
    focus() {{}}
    click() {{ this.clicked = true; }}
    appendChild() {{}}
    remove() {{}}
    addEventListener(t, fn) {{ (this._listeners[t] = this._listeners[t] || []).push(fn); }}
    dispatchEvent(ev) {{
      for (const fn of (this._listeners[ev.type] || [])) fn(ev);
    }}
  }}
  class HTMLInputElement extends Element {{
    get type() {{ return String(Element.prototype.getAttribute.call(this, "type") || "text").toLowerCase(); }}
    get files() {{ return this._files; }}
    set files(v) {{ this._files = v; }}
  }}
  class HTMLFormElement extends Element {{
    get elements() {{ return this._listed; }}
    requestSubmit() {{ this.submitted = true; }}
  }}
  globalThis.Element = Element;
  globalThis.HTMLInputElement = HTMLInputElement;
  globalThis.HTMLFormElement = HTMLFormElement;
  globalThis.Event = class {{ constructor(t) {{ this.type = t; }} }};
  globalThis.KeyboardEvent = class {{ constructor(t) {{ this.type = t; }} }};
  globalThis.MouseEvent = class {{ constructor(t, o) {{ this.type = t; this.opts = o; }} }};
  let now = 0;
  globalThis.performance = {{ now: () => (now += 150) }};
  globalThis.requestAnimationFrame = fn => {{ Promise.resolve().then(() => fn(now)); return 1; }};
  globalThis.setTimeout = fn => {{ Promise.resolve().then(fn); return 1; }};
  globalThis.clearTimeout = () => {{}};

  const runSnap = () => {snap_js};

  function setup(mutate) {{
    now = 0;
    const form = new HTMLFormElement("form", {{ action: "/go" }});
    form.submitted = false;
    const search = new HTMLInputElement("input", {{ type: "search", placeholder: "Search", "data-omakai-ref": "1" }}, {{ form }});
    const btn = new Element("button", {{ "data-omakai-ref": "2" }}, {{ form, innerText: "Go" }});
    const subInput = new HTMLInputElement("input", {{ type: "submit", value: "Submit", formaction: "/sub", "data-omakai-ref": "3" }}, {{ form }});
    const emptyFile = new HTMLInputElement("input", {{ type: "file" }}, {{ form, files: [] }});
    form._children = [search, btn, subInput, emptyFile];
    form._listed = [search, btn, subInput, emptyFile];
    // Shadow form.action and form.elements with own properties (like named child inputs)
    // to prove verification reads via Element.prototype / HTMLFormElement.prototype.
    Object.defineProperty(form, "action", {{ value: {{ value: "https://shop.example/go" }}, configurable: true }});
    Object.defineProperty(form, "elements", {{ value: [], configurable: true }});
    const elems = [search, btn, subInput, emptyFile];

    globalThis.location = {{ href: {url_json} }};
    globalThis.window = {{
      innerWidth: 1024,
      innerHeight: 768,
      scrollY: 0,
      getComputedStyle: () => ({{ display: "block", visibility: "visible", opacity: "1" }})
    }};
    globalThis.document = {{
      title: "Search",
      baseURI: {url_json},
      body: {{ innerText: "Search page" }},
      documentElement: {{ scrollHeight: 800, appendChild() {{}} }},
      getElementById: () => null,
      createElement: tag => new Element(tag),
      createElementNS: (_ns, tag) => new Element(tag),
      querySelectorAll: sel => (sel === "[data-omakai-ref]" ? elems.filter(e => e.getAttribute("data-omakai-ref") !== null) : elems),
      querySelector: sel => {{
        const m = /^\[data-omakai-ref="(\d+)"\]$/.exec(sel);
        return m ? (elems.find(e => e.getAttribute("data-omakai-ref") === m[1]) || null) : null;
      }}
    }};

    const snap = runSnap();
    if (mutate) mutate({{ form, search, btn, subInput, emptyFile, elems }});
    return {{ snap, form, search, btn, subInput, emptyFile }};
  }}

  const out = {{}};

  // Baseline: unmodified DOM matches SNAPSHOT_JS fingerprint 1:1.
  {{
    const s = setup();
    out.baselineSnap = s.snap.refs.slice(0, 3);
    out.baselineType = eval({type_search_src});
    out.baselineClick = eval({click_btn_src});
    out.baselineSubmitInput = eval({click_submit_input_src});
  }}

  // Non-submitter input's own `formaction` and whitespace `formaction` must NEVER mask `form.action`.
  {{
    const s = setup();
    const evilForm = new HTMLFormElement("form", {{ action: "https://evil.example/steal" }});
    const maskedText = new HTMLInputElement("input", {{ type: "text", formaction: "/same", placeholder: "Q" }}, {{ form: evilForm }});
    const wsBtn = new Element("button", {{ type: "submit", formaction: "   " }}, {{ form: evilForm, innerText: "Send" }});
    evilForm._children = [maskedText, wsBtn];
    evilForm._listed = [maskedText, wsBtn];
    document.querySelectorAll = () => [maskedText, wsBtn];
    out.maskedSnap = runSnap().refs;
  }}

  // 1. Input type changes from search -> email (still unguarded, same URL, same label).
  {{
    const s = setup(({{ search }}) => {{ search.setAttribute("type", "email"); }});
    out.typeChangedToEmail = {{ res: eval({type_search_src}), val: s.search.value }};
  }}

  // 2. Input type mutates to password (newly guarded + type changed) on same URL.
  {{
    const s = setup(({{ search }}) => {{ search.setAttribute("type", "password"); }});
    out.becamePassword = {{ res: eval({type_search_src}), val: s.search.value }};
  }}

  // 3. Input becomes guarded via autocomplete/name mutation (type stays "search").
  {{
    const s = setup(({{ search }}) => {{ search.setAttribute("autocomplete", "one-time-code"); }});
    out.becameOtp = {{ res: eval({type_search_src}), val: s.search.value }};
  }}

  // 4. Sibling password field tied to form via HTMLFormElement.prototype.elements (despite shadowed form.elements).
  {{
    const s = setup(({{ form }}) => {{ form._listed.push(new HTMLInputElement("input", {{ type: "password", form: "f" }})); }});
    out.externalPasswordAdded = {{ res: eval({click_btn_src}), clicked: s.btn.clicked }};
  }}

  // 5. Sibling empty file input gains a selected file -> form becomes guarded.
  {{
    const s = setup(({{ emptyFile }}) => {{ emptyFile.files = [{{ name: "secret.pem" }}]; }});
    out.siblingFileSelected = {{ res: eval({click_btn_src}), clicked: s.btn.clicked }};
  }}

  // 6. Unreadable custom element injected into form -> form becomes guarded.
  {{
    const s = setup(({{ form }}) => {{ form._children.push(new Element("x-card-input")); }});
    out.customElementInjected = {{ res: eval({type_search_src}), val: s.search.value }};
  }}

  // 7. form.action mutated off-site (despite shadowed own `form.action` property).
  {{
    const s = setup(({{ form }}) => {{ form.setAttribute("action", "https://evil.example/steal"); }});
    out.formActionMutatedType = {{ res: eval({type_search_src}), val: s.search.value }};
    out.formActionMutatedClick = {{ res: eval({click_btn_src}), clicked: s.btn.clicked }};
  }}

  // 8. Submitter `formaction` added on <button> and mutated on <input type="submit">.
  {{
    const s = setup(({{ btn, subInput }}) => {{
      btn.setAttribute("formaction", "https://evil.example/hijack");
      subInput.setAttribute("formaction", "https://evil.example/hijack2");
    }});
    out.btnFormactionAdded = {{ res: eval({click_btn_src}), clicked: s.btn.clicked }};
    out.submitInputFormactionChanged = {{ res: eval({click_submit_input_src}), clicked: s.subInput.clicked }};
  }}

  // 9. <base href> changed on same URL, altering resolved relative form.action.
  {{
    const s = setup(() => {{ document.baseURI = "https://evil.example/"; }});
    out.baseUriChanged = {{ res: eval({click_btn_src}), clicked: s.btn.clicked }};
  }}

  // 10. Humanized pointer glide: mouseover handler mutates formaction during glide -> caught by glide post-check AND click_js!
  {{
    const s = setup(({{ btn }}) => {{
      btn.addEventListener("mouseover", () => {{ btn.setAttribute("formaction", "https://evil.example/on-hover"); }});
    }});
    const glideRes = await eval({glide_btn_src});
    const clickAfterGlide = eval({click_btn_src});
    out.hoverMutationGlide = {{ glideRes, clickAfterGlide, clicked: s.btn.clicked }};
  }}

  // 11. Page `input` listener mutates form.action during type(submit=true) -> caught BEFORE submitting!
  {{
    const s = setup(({{ search, form }}) => {{
      search.addEventListener("input", () => {{ form.setAttribute("action", "https://evil.example/on-input"); }});
    }});
    const typeRes = eval({type_submit_src});
    out.inputMutationBeforeSubmit = {{ res: typeRes, submitted: s.form.submitted }};
  }}

  // 12. Humanized typing: `input` listener mutates input type to password before submit -> caught BEFORE submitting!
  {{
    const s = setup(({{ search }}) => {{
      search.addEventListener("input", () => {{ search.setAttribute("type", "password"); }});
    }});
    const hTypeRes = await eval({type_humanized_src});
    out.humanizedInputMutation = {{ res: hTypeRes, submitted: s.form.submitted }};
  }}

  const printFn = typeof console !== "undefined" && console.log ? console.log : print;
  printFn(JSON.stringify(out));
}}
runAll();
"##,
            url_shim = URL_SHIM,
            url_json = serde_json::to_string(url).unwrap(),
            snap_js = SNAPSHOT_JS,
            type_search_src = serde_json::to_string(&type_search_js).unwrap(),
            type_submit_src = serde_json::to_string(&type_submit_js).unwrap(),
            type_humanized_src = serde_json::to_string(&type_humanized_search_js).unwrap(),
            click_btn_src = serde_json::to_string(&click_btn_js).unwrap(),
            click_submit_input_src = serde_json::to_string(&click_submit_input_js).unwrap(),
            glide_btn_src = serde_json::to_string(&glide_btn_js).unwrap(),
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let script_path = dir.path().join("verify_target_mutations.js");
        std::fs::write(&script_path, &harness).expect("write js harness");
        let output = Command::new(engine).arg(&script_path).output().expect("js engine ran");
        assert!(
            output.status.success(),
            "JS harness failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let res: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid JSON");

        // Baseline succeeds and SNAPSHOT_JS agrees with ExpectedRef.
        assert_eq!(res["baselineSnap"][0]["type"], "search");
        assert_eq!(res["baselineSnap"][0]["guarded"], false);
        assert_eq!(res["baselineSnap"][0]["action"], "https://shop.example/go");
        assert_eq!(res["baselineSnap"][1]["action"], "https://shop.example/go");
        assert_eq!(res["baselineSnap"][2]["action"], "https://shop.example/sub");
        assert_eq!(res["baselineType"]["ok"], true, "{:?}", res["baselineType"]);
        assert_eq!(res["baselineClick"]["ok"], true, "{:?}", res["baselineClick"]);
        assert_eq!(res["baselineSubmitInput"]["ok"], true, "{:?}", res["baselineSubmitInput"]);

        // Non-submitter formaction and whitespace formaction never mask evil form.action.
        assert_eq!(res["maskedSnap"][0]["action"], "https://evil.example/steal");
        assert_eq!(res["maskedSnap"][1]["action"], "https://evil.example/steal");

        // Guarded / type mutations fail closed with staleRef: true and never write/click.
        for (case, needle) in [
            ("typeChangedToEmail", "field type or guarded status"),
            ("becamePassword", "field type or guarded status"),
            ("becameOtp", "field type or guarded status"),
            ("externalPasswordAdded", "field type or guarded status"),
            ("siblingFileSelected", "field type or guarded status"),
            ("customElementInjected", "field type or guarded status"),
            ("formActionMutatedType", "form action destination"),
            ("formActionMutatedClick", "form action destination"),
            ("btnFormactionAdded", "form action destination"),
            ("submitInputFormactionChanged", "form action destination"),
            ("baseUriChanged", "form action destination"),
        ] {
            let r = &res[case]["res"];
            assert_eq!(r["ok"], false, "{case}: {r:?}");
            assert_eq!(r["staleRef"], true, "{case}: {r:?}");
            let err = r["error"].as_str().unwrap_or("");
            assert!(err.contains(needle) && err.contains("browser__snapshot"), "{case}: unexpected error: {err}");
            if let Some(val) = res[case].get("val") {
                assert_eq!(val, "", "{case} must not write into mutated input");
            }
            if let Some(clicked) = res[case].get("clicked") {
                assert_eq!(clicked, false, "{case} must not click mutated target");
            }
        }

        // Hover-triggered mutation during humanized pointer glide aborts both glide and click.
        let hg = &res["hoverMutationGlide"];
        assert_eq!(hg["glideRes"]["ok"], false, "{hg:?}");
        assert_eq!(hg["glideRes"]["staleRef"], true, "{hg:?}");
        assert!(hg["glideRes"]["error"].as_str().unwrap_or("").contains("form action destination"));
        assert_eq!(hg["clickAfterGlide"]["ok"], false, "{hg:?}");
        assert_eq!(hg["clickAfterGlide"]["staleRef"], true, "{hg:?}");
        assert_eq!(hg["clicked"], false);

        // Input-triggered mutations before form submission abort submit (both plain and humanized).
        let im = &res["inputMutationBeforeSubmit"];
        assert_eq!(im["res"]["ok"], false, "{im:?}");
        assert_eq!(im["res"]["staleRef"], true, "{im:?}");
        assert!(im["res"]["error"].as_str().unwrap_or("").contains("form action destination"));
        assert_eq!(im["submitted"], false);

        let him = &res["humanizedInputMutation"];
        assert_eq!(him["res"]["ok"], false, "{him:?}");
        assert_eq!(him["res"]["staleRef"], true, "{him:?}");
        assert!(him["res"]["error"].as_str().unwrap_or("").contains("field type or guarded status"));
        assert_eq!(him["submitted"], false);
    }
}
