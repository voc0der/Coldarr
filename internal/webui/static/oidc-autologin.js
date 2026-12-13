(function () {
  "use strict";

  // Longest the splash waits for its logo before leaving for the provider
  // anyway: a slow or broken image must never hold up signing in.
  var LOGO_WAIT_MS = 1000;

  var login = document.querySelector("#oidc-login[data-auto-login]");
  if (!login) {
    return;
  }

  var left = false;
  function go() {
    if (left) {
      return;
    }
    left = true;
    // This script runs from the committed same-origin login document. Using
    // replace keeps that transition page out of the browser's back history.
    window.location.replace(login.href);
  }

  // Leaving while the logo is still downloading cancels it, so the splash
  // would show without it for as long as the provider takes to answer.
  // Wait for it first; the page stays on screen until the provider's
  // response arrives.
  var logo = document.querySelector(".portal-icon");
  if (!logo || logo.complete) {
    go();
    return;
  }
  logo.addEventListener("load", go);
  logo.addEventListener("error", go);
  window.setTimeout(go, LOGO_WAIT_MS);
})();
