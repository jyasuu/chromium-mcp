//! Locator dictionary and cleaned HTML (feature: `locators`).
//!
//! Both tools run a small script inside the page. `inspect_locators` lists the
//! interactive elements together with a *recommended Playwright locator* chosen
//! in order of stability: test id, label, role + name, placeholder, CSS.
//! `get_content_clean` returns HTML without scripts/styles/svg and with only
//! the attributes that matter for locating elements.

/// Script for `inspect_locators`. Called as `(SCRIPT)(options)`.
pub const INSPECT_SCRIPT: &str = r#"
function (o) {
  // Target mode (used by `record`): compute the locator of ONE element, given
  // either as `this` (callFunctionOn) or via o.targetSelector.
  const target = o.targetSelector ? document.querySelector(o.targetSelector) : (o.useThis ? this : null);
  if ((o.targetSelector || o.useThis) && !target) return { error: 'target element not found' };
  const root = target ? document.body : document.querySelector(o.selector || 'body');
  if (!root) return { error: 'no element matches selector ' + (o.selector || 'body') };
  const txt = s => (s || '').replace(/\s+/g, ' ').trim();
  const q = s => "'" + String(s).replace(/\\/g, '\\\\').replace(/'/g, "\\'") + "'";
  const INPUT_ROLE = { button:'button', submit:'button', reset:'button', image:'button',
    checkbox:'checkbox', radio:'radio', range:'slider', number:'spinbutton', search:'searchbox' };
  const TAG_ROLE = { button:'button', select:'combobox', textarea:'textbox', summary:'button' };
  const INTERACTIVE_ROLES = new Set(['button','link','checkbox','radio','switch','tab','menuitem',
    'menuitemcheckbox','menuitemradio','option','textbox','searchbox','combobox','slider','spinbutton','treeitem']);

  function typeOf(el) { return (el.getAttribute('type') || 'text').toLowerCase(); }
  function roleOf(el) {
    const r = el.getAttribute('role');
    if (r) return r.split(/\s+/)[0];
    const tag = el.tagName.toLowerCase();
    if (tag === 'input') return INPUT_ROLE[typeOf(el)] || 'textbox';
    if (tag === 'a') return el.hasAttribute('href') ? 'link' : null;
    return TAG_ROLE[tag] || null;
  }
  function labelOf(el) {
    if (el.labels && el.labels.length)
      return txt(Array.from(el.labels).map(l => l.innerText || l.textContent).join(' '));
    const lb = el.getAttribute('aria-labelledby');
    if (lb) return txt(lb.split(/\s+/).map(i => { const e = document.getElementById(i); return e ? e.textContent : ''; }).join(' '));
    return '';
  }
  function isTextual(el) {
    const tag = el.tagName.toLowerCase();
    if (tag === 'select' || tag === 'textarea') return true;
    return tag === 'input' && !['button','submit','reset','image'].includes(typeOf(el));
  }
  function nameOf(el) {
    const aria = txt(el.getAttribute('aria-label'));
    if (aria) return aria;
    if (isTextual(el)) return labelOf(el) || txt(el.getAttribute('placeholder')) || txt(el.getAttribute('title'));
    const tag = el.tagName.toLowerCase();
    if (tag === 'input') return txt(el.value) || txt(el.getAttribute('title'));
    return txt(el.innerText) || txt(el.getAttribute('title')) || txt((el.querySelector('img[alt]') || {}).alt);
  }
  function visible(el) {
    const r = el.getBoundingClientRect(), cs = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
  }
  function cssOf(el) {
    if (el.id && document.querySelectorAll('#' + CSS.escape(el.id)).length === 1) return '#' + CSS.escape(el.id);
    const tag = el.tagName.toLowerCase(), nm = el.getAttribute('name');
    if (nm) { const c = tag + '[name="' + nm.replace(/"/g, '\\"') + '"]';
      if (document.querySelectorAll(c).length === 1) return c; }
    const parts = []; let cur = el;
    while (cur && cur.nodeType === 1 && cur !== document.body && parts.length < 4) {
      const t = cur.tagName.toLowerCase();
      const sib = cur.parentElement ? Array.from(cur.parentElement.children).filter(c => c.tagName === cur.tagName) : [];
      parts.unshift(sib.length > 1 ? t + ':nth-of-type(' + (sib.indexOf(cur) + 1) + ')' : t);
      cur = cur.parentElement;
    }
    return parts.join(' > ');
  }

  const SEL = 'a[href],button,input,select,textarea,summary,[role],[contenteditable=""],[contenteditable="true"],[data-testid],[data-test],[data-qa],[tabindex]';
  const items = [];
  let total = 0;
  function describe(el) {
    const tag = el.tagName.toLowerCase();
    const role = roleOf(el);
    const testid = el.getAttribute('data-testid') || el.getAttribute('data-test') || el.getAttribute('data-qa') || '';
    const textual = isTextual(el);
    const label = textual ? labelOf(el) : '';
    const placeholder = txt(el.getAttribute('placeholder'));
    // The accessible name is only the placeholder when nothing else names it.
    const placeholderOnly = textual && !!placeholder && !label &&
      !txt(el.getAttribute('aria-label')) && !txt(el.getAttribute('title'));
    return { el, tag, role, testid, name: nameOf(el), type: tag === 'input' ? typeOf(el) : '',
      label, placeholder, placeholderOnly };
  }
  const candidates = Array.from(root.querySelectorAll(SEL));
  // querySelectorAll never returns the root itself.
  if (root !== document.body && root.matches(SEL)) candidates.unshift(root);
  for (const el of candidates) {
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' && typeOf(el) === 'hidden') continue;
    const role = roleOf(el);
    const testid = el.getAttribute('data-testid') || el.getAttribute('data-test') || el.getAttribute('data-qa') || '';
    const interactive = testid || (role && INTERACTIVE_ROLES.has(role)) || el.hasAttribute('contenteditable') ||
      (el.hasAttribute('tabindex') && el.getAttribute('tabindex') !== '-1' && txt(el.innerText));
    if (!interactive) continue;
    if (!o.includeHidden && !visible(el)) continue;
    total++;
    if (items.length >= o.maxItems && el !== target) continue;
    items.push(describe(el));
  }
  // The target may be a plain element (e.g. a div with a click handler): make
  // sure it takes part in duplicate detection like any other control.
  if (target && !items.some(it => it.el === target)) items.push(describe(target));

  // Build a locator per item, then make duplicates unambiguous.
  for (const it of items) {
    if (it.testid) it.base = 'getByTestId(' + q(it.testid) + ')';
    else if (it.label) it.base = 'getByLabel(' + q(it.label) + ')';
    else if (it.placeholderOnly) it.base = 'getByPlaceholder(' + q(it.placeholder) + ')';
    else if (it.role && it.name) it.base = 'getByRole(' + q(it.role) + ', { name: ' + q(it.name) + ' })';
    else if (it.placeholder) it.base = 'getByPlaceholder(' + q(it.placeholder) + ')';
    else it.base = 'locator(' + q(cssOf(it.el)) + ')';
    it.kind = it.base.split('(')[0];
  }
  for (const it of items) {
    // Playwright matches names as case-insensitive substrings: use exact when
    // another control of the same role has a longer name containing this one.
    if (it.kind === 'getByRole' || it.kind === 'getByLabel') {
      const field = it.kind === 'getByRole' ? 'name' : 'label';
      const mine = (it[field] || '').toLowerCase();
      const clash = items.some(o => o !== it && o.kind === it.kind && (o.role === it.role || it.kind === 'getByLabel') &&
        (o[field] || '').toLowerCase() !== mine && (o[field] || '').toLowerCase().includes(mine));
      if (clash) {
        it.base = it.kind === 'getByRole'
          ? 'getByRole(' + q(it.role) + ', { name: ' + q(it.name) + ', exact: true })'
          : 'getByLabel(' + q(it.label) + ', { exact: true })';
      }
    }
  }
  const seen = {}, count = {};
  items.forEach(it => { count[it.base] = (count[it.base] || 0) + 1; });
  const locs = items.map(it => {
    let loc = it.base;
    if (count[it.base] > 1) { seen[it.base] = (seen[it.base] || 0); loc += '.nth(' + (seen[it.base]++) + ')'; }
    return loc;
  });
  if (target) {
    const i = items.findIndex(it => it.el === target);
    return { locator: locs[i] };
  }
  const lines = items.map((it, i) => {
    const loc = locs[i];
    const flags = [];
    const el = it.el;
    if (el.disabled) flags.push('disabled');
    if (el.required) flags.push('required');
    if (el.checked) flags.push('checked');
    if (!visible(el)) flags.push('hidden');
    const href = it.tag === 'a' ? el.getAttribute('href') : '';
    const desc = '<' + it.tag + (it.type ? ' type=' + it.type : '') + '>' +
      (it.name && it.kind !== 'getByRole' ? ' "' + it.name.slice(0, 60) + '"' : '') +
      (flags.length ? ' [' + flags.join(',') + ']' : '') + (href ? ' → ' + href.slice(0, 100) : '');
    const css = it.kind !== 'locator' && el.id ? '  css: #' + el.id : '';
    return loc + '   ' + desc + css;
  });
  return { total, shown: items.length, lines };
}
"#;

/// Script for `get_content_clean`. Called as `(SCRIPT)(options)`.
pub const CLEAN_SCRIPT: &str = r#"
function (o) {
  const root = document.querySelector(o.selector || 'html');
  if (!root) return { error: 'no element matches selector ' + (o.selector || 'html') };
  const c = root.cloneNode(true);
  c.querySelectorAll('script,style,noscript,svg,template,link,meta,iframe,canvas,video,audio,source,head > title ~ *')
    .forEach(e => e.remove());
  const KEEP = new Set(['id','name','type','href','value','placeholder','role','for','action','method','alt',
    'title','data-testid','data-test','data-qa','disabled','required','checked','selected','readonly','multiple']);
  const walker = document.createTreeWalker(c, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_COMMENT | NodeFilter.SHOW_TEXT);
  const dead = [];
  let n = walker.currentNode;
  while (n) {
    if (n.nodeType === 8) dead.push(n);
    else if (n.nodeType === 3) { if (n.nodeValue.length > 300) n.nodeValue = n.nodeValue.slice(0, 300) + '…'; }
    else if (n.nodeType === 1) {
      for (const a of Array.from(n.attributes)) {
        if (!(KEEP.has(a.name) || a.name.startsWith('aria-'))) n.removeAttribute(a.name);
        else if (a.name === 'href' && a.value.length > 150) n.setAttribute('href', a.value.slice(0, 150) + '…');
      }
    }
    n = walker.nextNode();
  }
  dead.forEach(d => d.remove());
  return { html: c.outerHTML.replace(/>\s+</g, '><').replace(/\s{2,}/g, ' ') };
}
"#;

/// Build the expression handed to `eval_js`: `(function...)({...opts})`.
pub fn invocation(script: &str, options: &serde_json::Value) -> String {
    format!("({})({})", script.trim(), options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invocation_wraps_script_and_options() {
        let s = invocation("function (o) { return o; }", &json!({"selector": "form", "n": 1}));
        assert!(s.starts_with("(function (o)"));
        assert!(s.ends_with(r#")({"n":1,"selector":"form"})"#));
    }

    #[test]
    fn options_with_quotes_stay_valid_json() {
        let s = invocation("function(o){return o}", &json!({"selector": "a[href=\"x'y\"]"}));
        // serde_json escapes the double quotes; the single quote is plain text
        assert!(s.contains(r#"a[href=\"x'y\"]"#));
    }
}
