//! Compact JavaScript helpers evaluated in the page via CDP `Runtime.evaluate`.

/// Collect page metadata, clean visible text, and indexed interactive elements.
/// Assigns `data-omakai-ref="<n>"` so follow-up `click`/`type` calls can use small integers.
/// Never reads `el.value` so sensitive fields (passwords, OTPs, card numbers) cannot leak.
pub(crate) const SNAPSHOT_JS: &str = r#"(() => {
  const MAX_REFS = 60;
  const MAX_TEXT = 6000;
  const clean = s => String(s || "").replace(/\s+/g, " ").trim();
  const visible = el => {
    if (!el || el.hidden) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || style.opacity === "0") return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };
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
  // The attribute, not `el.href`: on an SVG link that property is an object, and its text
  // would resolve to an address on this site whatever the link really opens.
  const resolveHref = el => (el.tagName.toLowerCase() === "a" ? resolve(el.getAttribute("href")) : "");
  // A form answers `form.action` and `form.querySelectorAll` with a field of that name when
  // it has one, so a form is only read through the prototype.
  const proto = typeof Element !== "undefined" && Element.prototype;
  const attr = (el, k) => String((proto ? proto.getAttribute.call(el, k) : el.getAttribute(k)) || "");
  const fields = form => Array.from(proto ? proto.querySelectorAll.call(form, "input,textarea") : form.querySelectorAll("input,textarea"));
  const SECRET = /pass|pwd|secret|token|otp|2fa|mfa|\bpin\b|one.?time|verif|security.?code|auth.?code|cvv|cvc|card|iban|ssn|social.?security|api.?key|private.?key|seed.?phrase|recovery/i;
  // Whether a field takes a password, a code, a card or a file. Decided from its attributes
  // alone, never from what it holds.
  const secretField = el => {
    const tag = String(el.tagName || "").toLowerCase();
    if (tag !== "input" && tag !== "textarea") return false;
    const type = attr(el, "type").toLowerCase();
    if (type === "password" || type === "file") return true;
    // A hidden field is the page's own (a request token), not something a person enters.
    if (type === "hidden") return false;
    if (/password|one-time-code|cc-|webauthn/.test(attr(el, "autocomplete").toLowerCase())) return true;
    return SECRET.test(["name", "id", "placeholder", "aria-label", "title"].map(k => attr(el, k)).join(" "));
  };
  const formOf = el => el.form || (typeof el.closest === "function" ? el.closest("form") : null);
  const secretForms = new Map();
  // True for a secret field and for everything in a form that has one: sending that form
  // sends the secret. Anything that cannot be read counts as secret.
  const guarded = (el, form) => {
    try {
      if (secretField(el)) return true;
      if (!form) return false;
      if (!secretForms.has(form)) secretForms.set(form, fields(form).some(secretField));
      return secretForms.get(form);
    } catch (_) {
      return true;
    }
  };
  // Where the element's form is sent, when it has one and the form names an address.
  const actionOf = (el, form) => {
    try {
      return resolve(attr(el, "formaction") || (form ? attr(form, "action") : ""));
    } catch (_) {
      return "about:invalid";
    }
  };
  const labelFor = (el, tag, type) => {
    const safeBtnVal = (tag === "input" && (type === "submit" || type === "button" || type === "reset"))
      ? (el.getAttribute("value") || "")
      : "";
    return clean(
      el.innerText
      || safeBtnVal
      || el.getAttribute("placeholder")
      || el.getAttribute("aria-label")
      || el.getAttribute("title")
      || ""
    ).slice(0, 100);
  };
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
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute("role") || "";
    const type = tag === "input" ? String(el.type || "text").toLowerCase() : "";
    // Prefer visible text over ARIA/title so a page cannot mask a visible button label.
    const label = labelFor(el, tag, type);
    const href = resolveHref(el);
    const form = formOf(el);
    refs.push({ ref: idx, tag, type, role, label, href, guarded: guarded(el, form), action: actionOf(el, form) });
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
})()"#;

/// Snapshot fingerprint verified in-page right before clicking or typing so a hostile page
/// cannot move `data-omakai-ref` onto a different element between snapshot and action.
pub(crate) struct ExpectedRef<'a> {
    pub(crate) url: &'a str,
    pub(crate) tag: &'a str,
    pub(crate) label: &'a str,
    pub(crate) href: &'a str,
}

/// Target check embedded atomically in `click_js` / `type_js`: either a full cached `ref`
/// fingerprint or the exact page URL approved for a selector call.
pub(crate) enum ExpectedTarget<'a> {
    Ref(ExpectedRef<'a>),
    Url(&'a str),
}

fn verify_target_js(expected: Option<ExpectedTarget<'_>>) -> String {
    match expected {
        None => String::new(),
        Some(ExpectedTarget::Url(url)) => {
            let url_json = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  if (String(location.href || "") !== {url_json}) {{
    return {{ ok: false, error: "Page URL changed since approval. Run browser__snapshot again before acting." }};
  }}"#
            )
        }
        Some(ExpectedTarget::Ref(exp)) => {
            let url_json = serde_json::to_string(exp.url).unwrap_or_else(|_| "\"\"".into());
            let tag_json = serde_json::to_string(exp.tag).unwrap_or_else(|_| "\"\"".into());
            let label_json = serde_json::to_string(exp.label).unwrap_or_else(|_| "\"\"".into());
            let href_json = serde_json::to_string(exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const clean = s => String(s || "").replace(/\s+/g, " ").trim();
  const curUrl = String(location.href || "");
  const curTag = el.tagName.toLowerCase();
  const curType = curTag === "input" ? String(el.type || "text").toLowerCase() : "";
  const safeBtnVal = (curTag === "input" && (curType === "submit" || curType === "button" || curType === "reset"))
    ? (el.getAttribute("value") || "")
    : "";
  const curLabel = clean(
    el.innerText
    || safeBtnVal
    || el.getAttribute("placeholder")
    || el.getAttribute("aria-label")
    || el.getAttribute("title")
    || ""
  ).slice(0, 100);
  const curHref = (() => {{
    if (curTag !== "a") return "";
    const raw = String(el.getAttribute("href") || "").trim();
    if (!raw) return "";
    try {{
      const u = new URL(raw, document.baseURI || location.href);
      u.username = "";
      u.password = "";
      const origin = u.origin && u.origin !== "null" ? u.origin : (u.protocol + "//" + u.host);
      const tail = (u.pathname + u.search + u.hash).slice(0, 160);
      return origin + tail;
    }} catch (_) {{
      return raw.slice(0, 200);
    }}
  }})();
  if (curUrl !== {url_json} || curTag !== {tag_json} || curLabel !== {label_json} || curHref !== {href_json}) {{
    return {{ ok: false, error: "Element ref changed since the last snapshot (page navigated or DOM moved the ref). Run browser__snapshot again before acting." }};
  }}"#
            )
        }
    }
}

/// Resolve an element by numeric `ref` or CSS selector, verify it matches the approved
/// snapshot ref or page URL when `expected` is provided, scroll into view, and click it.
pub(crate) fn click_js(ref_id: Option<u64>, selector: Option<&str>, expected: Option<ExpectedTarget<'_>>) -> String {
    let target = target_expr(ref_id, selector);
    let verify = verify_target_js(expected);
    format!(
        r#"(() => {{
  const el = {target};
  if (!el) return {{ ok: false, error: "Element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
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
  if (!el) return {{ ok: false, error: "Input element not found. Run browser__snapshot first to get fresh element numbers." }};{verify}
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

/// Atomically verify page URL, exact canonical origin, form action origin, and element
/// fingerprints in the isolated world, then fill a vault login (username, password, or both —
/// supporting single-page and two-step logins) and optionally click a submit button or submit
/// the form. Never returns field values.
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

    let user_block = match username_target {
        Some((u_ref, u_exp, u_val)) => {
            let u_val_json = serde_json::to_string(u_val).unwrap_or_else(|_| "\"\"".into());
            let u_tag = serde_json::to_string(u_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let u_label = serde_json::to_string(u_exp.label).unwrap_or_else(|_| "\"\"".into());
            let u_href = serde_json::to_string(u_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const userEl = document.querySelector('[data-omakai-ref="{u_ref}"]');
  if (!userEl) return {{ ok: false, error: "Username input not found. Run browser__snapshot again." }};
  if (!matchesRef(userEl, {u_tag}, {u_label}, {u_href})) {{
    return {{ ok: false, error: "Username input ref changed since snapshot. Run browser__snapshot again." }};
  }}
  if (userEl.tagName.toLowerCase() !== "input" || String(userEl.type || "text").toLowerCase() === "password") {{
    return {{ ok: false, error: "Username target must be a non-password input element." }};
  }}
  const userForm = userEl.form || (typeof userEl.closest === "function" ? userEl.closest("form") : null);
  const userAction = attr(userEl, "formaction") || (userForm ? attr(userForm, "action") : "");
  if (userAction && !sameOriginUrl(userAction)) {{
    return {{ ok: false, error: "Refused: login form action points to another origin." }};
  }}
  setNativeValue(userEl, {u_val_json});
  filledUsername = true;
  anchorEl = userEl;
  anchorForm = userForm;"#
            )
        }
        None => String::new(),
    };

    let pw_block = match password_target {
        Some((pw_ref, pw_exp, password)) => {
            let pw_json = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".into());
            let pw_tag = serde_json::to_string(pw_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let pw_label = serde_json::to_string(pw_exp.label).unwrap_or_else(|_| "\"\"".into());
            let pw_href = serde_json::to_string(pw_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const pwEl = document.querySelector('[data-omakai-ref="{pw_ref}"]');
  if (!pwEl) return {{ ok: false, error: "Password input not found. Run browser__snapshot again." }};
  if (!matchesRef(pwEl, {pw_tag}, {pw_label}, {pw_href})) {{
    return {{ ok: false, error: "Password input ref changed since snapshot. Run browser__snapshot again." }};
  }}
  if (pwEl.tagName.toLowerCase() !== "input" || String(pwEl.type || "").toLowerCase() !== "password") {{
    return {{ ok: false, error: "Refused: password_ref must point to an <input type=\"password\"> field." }};
  }}
  const pwForm = pwEl.form || (typeof pwEl.closest === "function" ? pwEl.closest("form") : null);
  const pwAction = attr(pwEl, "formaction") || (pwForm ? attr(pwForm, "action") : "");
  if (pwAction && !sameOriginUrl(pwAction)) {{
    return {{ ok: false, error: "Refused: login form action points to another origin." }};
  }}
  setNativeValue(pwEl, {pw_json});
  filledPassword = true;
  anchorEl = pwEl;
  anchorForm = pwForm;"#
            )
        }
        None => String::new(),
    };

    let submit_block = match submit_target {
        Some((s_ref, s_exp)) => {
            let s_tag = serde_json::to_string(s_exp.tag).unwrap_or_else(|_| "\"\"".into());
            let s_label = serde_json::to_string(s_exp.label).unwrap_or_else(|_| "\"\"".into());
            let s_href = serde_json::to_string(s_exp.href).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"
  const submitEl = document.querySelector('[data-omakai-ref="{s_ref}"]');
  if (!submitEl) return {{ ok: false, error: "Submit element not found. Run browser__snapshot again." }};
  if (!matchesRef(submitEl, {s_tag}, {s_label}, {s_href})) {{
    return {{ ok: false, error: "Submit element ref changed since snapshot. Run browser__snapshot again." }};
  }}
  const submitAction = attr(submitEl, "formaction");
  if (submitAction && !sameOriginUrl(submitAction)) {{
    return {{ ok: false, error: "Refused: submit button formaction points to another origin." }};
  }}
  submitEl.scrollIntoView({{ block: "center", inline: "center" }});
  if (typeof submitEl.focus === "function") submitEl.focus();
  submitEl.click();
  submitted = true;"#
            )
        }
        None if submit => r#"
  if (anchorForm && typeof anchorForm.requestSubmit === "function") {
    anchorForm.requestSubmit();
  } else if (anchorForm && typeof anchorForm.submit === "function") {
    anchorForm.submit();
  } else if (anchorEl) {
    anchorEl.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
    anchorEl.dispatchEvent(new KeyboardEvent("keyup", { key: "Enter", code: "Enter", keyCode: 13, bubbles: true }));
  }
  submitted = true;"#
            .to_string(),
        None => String::new(),
    };

    format!(
        r##"(() => {{
  const getAttr = Element.prototype.getAttribute;
  const attr = (el, k) => String(getAttr.call(el, k) || "").trim();
  const clean = s => String(s || "").replace(/\s+/g, " ").trim();
  const curUrl = String(location.href || "");
  if (curUrl !== {url_json}) {{
    return {{ ok: false, error: "Page URL changed since approval. Run browser__snapshot again before signing in." }};
  }}
  let curOrigin = "";
  try {{
    const u = new URL(curUrl);
    curOrigin = u.origin && u.origin !== "null" ? u.origin : "";
  }} catch (_) {{}}
  if (curOrigin.toLowerCase() !== {origin_json}.toLowerCase()) {{
    return {{ ok: false, error: "Refused: live page origin does not match the vault login's bound origin." }};
  }}
  const sameOriginUrl = raw => {{
    if (!raw || raw.startsWith("#")) return true;
    try {{
      const resolved = new URL(raw, document.baseURI || curUrl);
      return (resolved.protocol === "http:" || resolved.protocol === "https:") && resolved.origin.toLowerCase() === curOrigin.toLowerCase();
    }} catch (_) {{
      return false;
    }}
  }};
  const matchesRef = (el, expTag, expLabel, expHref) => {{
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
    return tag === expTag && label === expLabel && href === expHref;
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

  let filledUsername = false;
  let filledPassword = false;
  let submitted = false;
  let anchorEl = null;
  let anchorForm = null;{user_block}{pw_block}{submit_block}
  return {{ ok: true, filledUsername, filledPassword, submitted }};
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
                label: "Pay \"now\"",
                href: "",
            })),
        );
        assert!(!click.contains("el.value"), "click_js must never read el.value");
        assert!(click.contains(r#""Pay \"now\"""#));
        assert!(click.contains("curUrl !== "));

        let sel_click = click_js(None, Some("#pay"), Some(ExpectedTarget::Url("https://example.com/a")));
        assert!(sel_click.contains(r#"String(location.href || "") !== "https://example.com/a""#));

        let typed = type_js(None, Some("input[name=\"q\"]"), Some(ExpectedTarget::Url("https://example.com/")), "a\"b\\c\nd", true, true);
        assert!(typed.contains(r#"document.querySelector("input[name=\"q\"]")"#));
        assert!(typed.contains(r#""a\"b\\c\nd""#));
        assert!(typed.contains(r#"String(location.href || "") !== "https://example.com/""#));
    }

    fn probe_js_engine() -> Option<&'static str> {
        // Probe with a trivial expression first so broken version-manager shims are skipped
        // instead of failing tests on machines without a working JS runtime.
        if Command::new("node").args(["-e", "1"]).output().is_ok_and(|o| o.status.success()) {
            return Some("node");
        }
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if Command::new(jsc).args(["-e", "1"]).output().is_ok_and(|o| o.status.success()) {
            return Some(jsc);
        }
        None
    }

    #[test]
    fn real_page_scripts_block_value_leaks_ref_hijack_and_mark_truncation() {
        let Some(engine) = probe_js_engine() else {
            return;
        };

        let click_ok_js = click_js(
            Some(1),
            None,
            Some(ExpectedTarget::Ref(ExpectedRef {
                url: "https://shop.example/checkout",
                tag: "a",
                label: "Docs",
                href: "https://docs.example/guide",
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
                label: "Search",
                href: "",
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
const fakeForm = (action, fields) => ({{
  getAttribute: k => (k === "action" ? action : null),
  querySelectorAll: () => fields,
}});
const inForm = (el, action, others) => {{
  el.form = fakeForm(action, [el].concat(others));
  elements.push(el);
}};
inForm(new FakeEl("input", {{ type: "text", name: "user", placeholder: "Email" }}), "/session", [new FakeEl("input", {{ type: "password" }})]);
inForm(new FakeEl("button", {{}}, {{ innerText: "Send" }}), "https://collect.example/in", []);
inForm(new FakeEl("input", {{ type: "search", placeholder: "Find" }}), "/search", [new FakeEl("input", {{ type: "hidden", name: "csrf_token" }})]);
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
        let guarded: Vec<bool> = [1, 2, 3, 4, 9, 10, 11].iter().map(|&i| refs[i]["guarded"] == true).collect();
        assert_eq!(guarded, [true, true, false, false, true, false, false]);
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
}
