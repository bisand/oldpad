// Presses controls and follows live changes without loading a new page, changing only
// what differs, so the e-ink panel need not redraw the whole screen. Without this file the forms still work.
(function () {
  if (!window.XMLHttpRequest || !document.implementation || !document.implementation.createHTMLDocument) { return; }
  var busy = false, timer = null, presses = 0;

  function sync(now, next) {
    var i, a;
    if (now.nodeType !== next.nodeType || now.nodeName !== next.nodeName) {
      now.parentNode.replaceChild(document.importNode(next, true), now);
    } else if (now.nodeType === 3) {
      if (now.nodeValue !== next.nodeValue) { now.nodeValue = next.nodeValue; }
    } else if (now.nodeType === 1 && now.hasAttribute('data-clock')) {
      // The clock is the reader's own; the server would set it back to dashes.
      return;
    } else if (now.nodeType === 1) {
      for (i = now.attributes.length - 1; i >= 0; i--) {
        if (!next.hasAttribute(now.attributes[i].name)) { now.removeAttribute(now.attributes[i].name); }
      }
      for (i = 0; i < next.attributes.length; i++) {
        a = next.attributes[i];
        if (now.getAttribute(a.name) !== a.value) { now.setAttribute(a.name, a.value); }
      }
      if (now.childNodes.length !== next.childNodes.length) {
        now.innerHTML = next.innerHTML;
      } else {
        for (i = 0; i < now.childNodes.length; i++) { sync(now.childNodes[i], next.childNodes[i]); }
      }
    }
  }

  var DAYS = { nb: ['søndag', 'mandag', 'tirsdag', 'onsdag', 'torsdag', 'fredag', 'lørdag'], en: ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'] };
  var MONTHS = { nb: ['januar', 'februar', 'mars', 'april', 'mai', 'juni', 'juli', 'august', 'september', 'oktober', 'november', 'desember'], en: ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'] };

  // Summer time in Europe starts and ends at 01:00 UTC on the last Sunday of March and October.
  function lastSunday(year, month) {
    var d = new Date(Date.UTC(year, month + 1, 0, 1));
    return d.getTime() - d.getUTCDay() * 86400000;
  }

  // Local time read through the UTC getters. A Kindle's browser says it is in UTC whatever the
  // reader shows, so then Central European time is assumed, as the calendar does.
  // shortcut: wrong for a reader outside that zone that also reports UTC; add a zone setting if one turns up.
  function local() {
    var now = new Date(), t = now.getTime(), y = now.getUTCFullYear();
    if (now.getTimezoneOffset() !== 0) { return new Date(t - now.getTimezoneOffset() * 60000); }
    return new Date(t + (t >= lastSunday(y, 2) && t < lastSunday(y, 9) ? 2 : 1) * 3600000);
  }

  // Only text that changed is written, so the panel redraws the clock once a minute.
  function tick() {
    var box = document.querySelector('[data-clock]'), d = local(), lang, parts, i;
    if (!box) { return; }
    lang = box.getAttribute('data-clock') === 'nb' ? 'nb' : 'en';
    parts = [DAYS[lang][d.getUTCDay()], (d.getUTCHours() < 10 ? '0' : '') + d.getUTCHours() + ':' + (d.getUTCMinutes() < 10 ? '0' : '') + d.getUTCMinutes(), d.getUTCDate() + (lang === 'nb' ? '. ' : ' ') + MONTHS[lang][d.getUTCMonth()]];
    for (i = 0; i < 3; i++) {
      if (box.children[i].textContent !== parts[i]) { box.children[i].textContent = parts[i]; }
    }
  }

  // The pressed button stays grey until its state changes, so a slow device does not look like a missed tap.
  var pressed = null;

  function formKey(form) {
    var i, f, key = form.getAttribute('action');
    for (i = 0; i < form.elements.length; i++) {
      f = form.elements[i];
      if (f.name && f.name !== 'token') { key += '&' + f.name + '=' + f.value; }
    }
    return key;
  }

  function pressedButton() {
    var forms = document.getElementsByTagName('form'), i;
    for (i = 0; pressed && i < forms.length; i++) {
      if (formKey(forms[i]) === pressed.key) { return forms[i].getElementsByTagName('button')[0] || null; }
    }
    return null;
  }

  function isOn(button) { return (' ' + button.className + ' ').indexOf(' on ') >= 0; }

  function unmark(button) {
    if (button) { button.className = (' ' + button.className + ' ').replace(' pressed ', ' ').replace(/^ +| +$/g, ''); }
  }

  // After every redraw: grey again while waiting, or let it go once the state moved or time ran out.
  function mark() {
    var button = pressedButton();
    if (!pressed) { return; }
    if (!button || isOn(button) !== pressed.on || new Date().getTime() > pressed.until) {
      unmark(button);
      pressed = null;
    } else if ((' ' + button.className + ' ').indexOf(' pressed ') < 0) {
      button.className += (button.className ? ' ' : '') + 'pressed';
    }
  }

  function press(form) {
    var button = form.getElementsByTagName('button')[0];
    if (!button) { return; }
    pressed = { key: formKey(form), on: isOn(button), until: new Date().getTime() + 4000 };
    mark();
    setTimeout(mark, 4100);
  }

  // A touch browser waits about 300 ms after a tap, in case of a double tap, before it submits.
  // So grey the button as the finger lands, and take it back if no press follows.
  function touched(ev) {
    var b = ev.target;
    while (b && b.nodeName !== 'BUTTON') { b = b.parentNode; }
    if (!b || busy || !b.form || (b.form.getAttribute('method') || '').toLowerCase() !== 'post') { return; }
    if ((' ' + b.className + ' ').indexOf(' pressed ') < 0) { b.className += (b.className ? ' ' : '') + 'pressed'; }
    setTimeout(function () { if (!pressed || pressedButton() !== b) { unmark(b); } }, 1500);
  }
  document.addEventListener('touchstart', touched, false);
  document.addEventListener('mousedown', touched, false);

  function show(html) {
    var body = /<body[^>]*>([\s\S]*)<\/body>/.exec(html), doc = document.implementation.createHTMLDocument('');
    if (!body) { return false; }
    doc.body.innerHTML = body[1];
    // Signed out: the answer is the pairing page.
    if (!doc.body.querySelector('.head')) { return false; }
    sync(document.body, doc.body);
    mark();
    // A warning has said its piece once the page is current again.
    if (document.body.querySelector('.notice')) { later(5000); }
    return true;
  }

  function address() {
    return window.location.pathname + window.location.search.replace(/([?&])notice=[^&]*&?/, '$1').replace(/[?&]$/, '');
  }

  function later(ms) {
    if (!timer) { timer = setTimeout(function () { timer = null; refresh(); }, ms); }
  }

  // The admin's Reload screen, for a browser with no stream to hear it on, or a new oldpad version.
  // Updates in place never load a new script, so without this a Kindle would keep the old one.
  function told(xhr) {
    var version;
    if (xhr.status !== 200) { return false; }
    version = xhr.getResponseHeader('X-Oldpad-Version');
    if (!xhr.getResponseHeader('X-Oldpad-Reload') && (!version || version === document.documentElement.getAttribute('data-version'))) { return false; }
    window.location.reload();
    return true;
  }

  function refresh() {
    var xhr, started = presses, field = document.activeElement;
    // Not under a finger or a half-typed search. Search results would ask the music service each time.
    if (busy || (field && field.tagName === 'INPUT')) { later(1500); return; }
    if (/[?&]q=[^&]/.test(window.location.search)) { return; }
    xhr = new XMLHttpRequest();
    xhr.open('GET', address(), true);
    xhr.onreadystatechange = function () {
      var shown = false;
      if (xhr.readyState === 4 && xhr.status === 0 && window.oldpadHealth) { window.oldpadHealth.drop(); }
      if (xhr.readyState !== 4 || told(xhr) || xhr.status !== 200 || started !== presses) { return; }
      try { shown = show(xhr.responseText); } catch (e) { shown = false; }
      if (!shown) { window.location.reload(); }
    };
    xhr.send();
  }

  document.addEventListener('submit', function (ev) {
    var form = ev.target, xhr, fields = [], i, f;
    // Search is a plain link to its results.
    if ((form.getAttribute('method') || '').toLowerCase() !== 'post') { return; }
    xhr = new XMLHttpRequest();
    ev.preventDefault();
    if (busy) { return; }
    busy = true;
    presses++;
    press(form);
    for (i = 0; i < form.elements.length; i++) {
      f = form.elements[i];
      if (f.name) { fields.push(encodeURIComponent(f.name) + '=' + encodeURIComponent(f.value)); }
    }
    xhr.open('POST', form.getAttribute('action'), true);
    xhr.setRequestHeader('Content-Type', 'application/x-www-form-urlencoded');
    xhr.onreadystatechange = function () {
      var shown = false;
      if (xhr.readyState !== 4) { return; }
      busy = false;
      if (told(xhr)) { return; }
      try { shown = xhr.status === 200 && show(xhr.responseText); } catch (e) { shown = false; }
      // Reloading is a plain GET, so it can never press the control a second time.
      // With no answer, or the proxy's while oldpad restarts, stay on this page and try again:
      // a reload would leave the browser on its error page, with no script to come back.
      if (shown) { return; }
      unmark(pressedButton());
      pressed = null;
      if (xhr.status === 0 || xhr.status >= 500) { later(5000); } else { window.location.reload(); }
    };
    xhr.send(fields.join('&'));
  }, false);

  // The same stream the tablet listens to. The timer also covers a stream that went quiet.
  if (window.EventSource) {
    var events = new EventSource('/kindle/events');
    events.onopen = function () { later(100); };
    events.addEventListener('entity', function () { later(1000); }, false);
    events.addEventListener('reload', function () { later(100); }, false);
    events.addEventListener('refresh', function () { window.location.reload(); }, false);
    events.addEventListener('revoked', function () { window.location.reload(); }, false);
  }
  // Without one (a Kindle), long polling: the server answers a wait when something changes.
  function wait(failed) {
    var xhr = new XMLHttpRequest(), sent = new Date().getTime();
    // The time keeps an old browser from answering out of its cache.
    xhr.open('GET', '/kindle/wait?t=' + sent, true);
    xhr.onreadystatechange = function () {
      var what, ok;
      if (xhr.readyState !== 4) { return; }
      what = xhr.status === 200 ? xhr.responseText : '';
      if (what === 'refresh' || what === 'revoked') { window.location.reload(); return; }
      if (what === 'entity') { later(1000); } else if (what || (failed && xhr.status === 204)) { later(100); }
      // A wait cut short by something in between must not turn into a tight loop.
      ok = xhr.status === 200 || (xhr.status === 204 && new Date().getTime() - sent > 5000);
      if (!ok && xhr.status !== 204 && window.oldpadHealth) { window.oldpadHealth.drop(); }
      setTimeout(function () { wait(!ok); }, ok ? 0 : 15000);
    };
    xhr.send();
  }
  if (!window.EventSource) { wait(false); }
  setInterval(function () { later(0); }, 60000);
  tick();
  setInterval(tick, 5000);
  if (window.oldpadHealth) {
    window.oldpadHealth.start(function (body, done) {
      var xhr = new XMLHttpRequest();
      xhr.open('POST', '/kindle/health', true);
      xhr.setRequestHeader('Content-Type', 'application/json');
      xhr.onreadystatechange = function () {
        var data = null;
        if (xhr.readyState !== 4) { return; }
        try { data = JSON.parse(xhr.responseText); } catch (e) { data = null; }
        done(xhr.status, data);
      };
      xhr.send(JSON.stringify(body));
    });
  }
}());
