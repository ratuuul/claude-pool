/* ------------------------------------------------------------------ */
/* Claude Pool — theme                                                  */
/* Runs before first paint so the ground never flashes the wrong way.  */
/* Light is the default. Dark is opt-in and remembered.                */
/* ------------------------------------------------------------------ */

(function () {
  "use strict";

  var KEY = "claude-pool-theme";
  var root = document.documentElement;

  var stored = null;
  try {
    stored = localStorage.getItem(KEY);
  } catch (e) {
    stored = null;
  }

  var prefersDark =
    window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;

  var theme = stored === "dark" || stored === "light" ? stored : prefersDark ? "dark" : "light";

  root.setAttribute("data-theme", theme);

  var meta = document.querySelector('meta[name="theme-color"]');
  if (meta) {
    meta.setAttribute("content", theme === "dark" ? "#05080d" : "#f4f2ee");
  }

  window.addEventListener("DOMContentLoaded", function () {
    var buttons = document.querySelectorAll("[data-theme-toggle]");

    var label = function (t) {
      return t === "dark" ? "Switch to light ground" : "Switch to dark ground";
    };

    Array.prototype.forEach.call(buttons, function (btn) {
      btn.setAttribute("aria-label", label(theme));
      btn.addEventListener("click", function () {
        theme = theme === "dark" ? "light" : "dark";
        root.setAttribute("data-theme", theme);
        try {
          localStorage.setItem(KEY, theme);
        } catch (e) {
          /* Private mode. The theme still applies for this visit. */
        }
        if (meta) {
          meta.setAttribute("content", theme === "dark" ? "#05080d" : "#f4f2ee");
        }
        Array.prototype.forEach.call(buttons, function (b) {
          b.setAttribute("aria-label", label(theme));
        });
      });
    });
  });
})();
