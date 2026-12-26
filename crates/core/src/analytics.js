/* Lacho analytics. No cookies, nothing stored in the browser. */
(function () {
  var w = window, d = document, l = location, n = navigator;
  if (w.__lachoAnalytics || n.webdriver) return;
  w.__lachoAnalytics = 1;
  var endpoint = "/_lacho/e", last = null, pv = null, ready = null;

  /* Chrome freezes the OS version in its user agent ("Android 10"); its
     client hints have the real one. */
  try {
    var uad = n.userAgentData;
    if (uad && uad.getHighEntropyValues) {
      ready = uad.getHighEntropyValues(["platformVersion"]).then(function (h) {
        pv = h.platformVersion || null;
      }, function () {});
    }
  } catch (e) {}

  function send(name, extra) {
    var body = { n: name, u: l.href, r: d.referrer || null, w: w.innerWidth };
    if (extra) body.p = extra;
    if (pv) body.pv = pv;
    var data = JSON.stringify(body);
    try {
      if (n.sendBeacon && n.sendBeacon(endpoint, data)) return;
    } catch (e) {}
    try {
      fetch(endpoint, { method: "POST", body: data, keepalive: true }).catch(function () {});
    } catch (e) {}
  }

  function pageview() {
    var here = l.pathname + l.search;
    if (here === last) return;
    last = here;
    send("pageview");
  }

  var push = history.pushState;
  if (push) {
    history.pushState = function () {
      var out = push.apply(this, arguments);
      pageview();
      return out;
    };
    w.addEventListener("popstate", pageview);
  }

  d.addEventListener("visibilitychange", function () {
    if (d.visibilityState === "hidden") send("leave");
  });

  /* lacho.track("signup", { plan: "pro" }) */
  w.lacho = w.lacho || {};
  w.lacho.track = function (name, props) {
    send(String(name), props && typeof props === "object" ? props : null);
  };

  if (d.visibilityState === "prerender") {
    d.addEventListener("visibilitychange", function once() {
      if (d.visibilityState === "prerender") return;
      d.removeEventListener("visibilitychange", once);
      pageview();
    });
  } else if (ready) {
    var done = false, go = function () { if (!done) { done = true; pageview(); } };
    ready.then(go, go);
    setTimeout(go, 300);
  } else {
    pageview();
  }
})();
