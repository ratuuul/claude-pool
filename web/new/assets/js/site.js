/* ------------------------------------------------------------------ */
/* Claude Pool — the sounding                                           */
/* Behaviour. No dependencies, no tracking.                             */
/*                                                                     */
/* The CSS does the heavy lifting via scroll-driven animations. This   */
/* file handles what CSS cannot: controls, state, and a fallback for   */
/* browsers without `animation-timeline`.                              */
/* ------------------------------------------------------------------ */

(function () {
  "use strict";

  var doc = document;
  var root = doc.documentElement;
  var reduce = window.matchMedia("(prefers-reduced-motion: reduce)");
  var supportsTimeline =
    CSS && CSS.supports && CSS.supports("animation-timeline: scroll(root)");

  /* ------------------------------------------------------------ header */

  var header = doc.querySelector(".site-header");
  var onScroll = function () {
    if (!header) return;
    header.classList.toggle("is-stuck", window.scrollY > 12);
  };
  onScroll();
  window.addEventListener("scroll", onScroll, { passive: true });

  /* ------------------------------------------------------- mobile menu */

  var menuBtn = doc.querySelector(".menu-toggle");
  var menu = doc.getElementById("mobile-menu");

  function closeMenu(returnFocus) {
    if (!menu || !menu.classList.contains("is-open")) return;
    menu.classList.remove("is-open");
    if (menuBtn) {
      menuBtn.setAttribute("aria-expanded", "false");
      menuBtn.setAttribute("aria-label", "Open menu");
      if (returnFocus) menuBtn.focus();
    }
  }

  if (menuBtn && menu) {
    menuBtn.addEventListener("click", function () {
      var open = menu.classList.toggle("is-open");
      menuBtn.setAttribute("aria-expanded", open ? "true" : "false");
      menuBtn.setAttribute("aria-label", open ? "Close menu" : "Open menu");
      if (open) {
        var first = menu.querySelector("a");
        if (first) first.focus();
      }
    });

    menu.addEventListener("click", function (event) {
      if (event.target.closest("a")) closeMenu(false);
    });

    doc.addEventListener("keydown", function (event) {
      if (event.key === "Escape") closeMenu(true);
    });

    window.addEventListener("resize", function () {
      if (window.innerWidth > 760) closeMenu(false);
    });
  }

  /* ================================================== depth fallback */

  /* Three cases.                                              */
  /*  1. Native scroll timelines → CSS drives everything.       */
  /*  2. No scroll timelines   → JS drives the depth counter.   */
  /*  3. Reduced motion        → depth is static, page is drawn. */

  var gauge = doc.querySelector(".gauge");
  var depthMax = 1900;

  if (gauge && reduce.matches) {
    /* Motion off: the sounding is still a sounding. Pin the depth
       to the full range so the readout shows a real measurement
       rather than a permanently-zero one.                            */
    gauge.style.setProperty("--depth", depthMax);
  } else if (gauge && !supportsTimeline) {
    var ticking = false;

    var updateDepth = function () {
      ticking = false;
      var max = doc.documentElement.scrollHeight - window.innerHeight;
      var p = max > 0 ? Math.min(1, Math.max(0, window.scrollY / max)) : 0;
      /* One write, on the gauge root. Everything inside inherits it. */
      gauge.style.setProperty("--depth", Math.round(p * depthMax));
      var marker = gauge.querySelector(".gauge-marker");
      if (marker) marker.style.top = p * 100 + "%";
      var readout = gauge.querySelector(".gauge-readout");
      if (readout) {
        readout.style.transform =
          "translateX(-50%) translateY(" + -p * 38 + "vh)";
      }
    };

    var requestDepth = function () {
      if (ticking) return;
      ticking = true;
      window.requestAnimationFrame(updateDepth);
    };

    updateDepth();
    window.addEventListener("scroll", requestDepth, { passive: true });
    window.addEventListener("resize", requestDepth);
  }

  /* The reveals need a fallback path wherever the native reveal
     won't run — no timeline support, or motion turned off.         */
  if (!supportsTimeline || reduce.matches) {
    var revealEls = doc.querySelectorAll(".reveal");
    Array.prototype.forEach.call(revealEls, function (el) {
      el.style.clipPath = "none";
    });

    var contourLines = doc.querySelectorAll(".contour-line");
    Array.prototype.forEach.call(contourLines, function (el) {
      el.style.strokeDashoffset = "0";
    });
  }

  /* ==================================================== the spotlight */

  /* One listener, one layer. Only on pointers that actually move.     */
  var spotlight = doc.querySelector(".spotlight");
  var pointerFine = window.matchMedia("(hover: hover) and (pointer: fine)");

  if (spotlight && pointerFine.matches && !reduce.matches) {
    var rafPending = false;
    var mx = 50;
    var my = 30;

    var paintSpotlight = function () {
      rafPending = false;
      root.style.setProperty("--mx", mx + "%");
      root.style.setProperty("--my", my + "%");
    };

    window.addEventListener(
      "pointermove",
      function (event) {
        mx = (event.clientX / window.innerWidth) * 100;
        my = (event.clientY / window.innerHeight) * 100;
        if (rafPending) return;
        rafPending = true;
        window.requestAnimationFrame(paintSpotlight);
      },
      { passive: true }
    );
  }

  /* ======================================================== the 3D tilt */

  /* Cards lean toward the cursor. One delegated listener for the      */
  /* whole page, one rAF, no per-card state. The transform is written   */
  /* to a CSS variable so CSS owns the composition.                     */

  var tiltTargets = doc.querySelectorAll("[data-tilt]");
  var console_ = doc.querySelector(".console");

  if (pointerFine.matches && !reduce.matches) {
    var tiltPending = false;
    var tiltActive = null;
    var event_x = 0;
    var event_y = 0;

    var paintTilt = function () {
      tiltPending = false;
      if (tiltActive) {
        var face = tiltActive.querySelector(".step-face") || tiltActive;
        var rect = face.getBoundingClientRect();
        var x = (event_x - rect.left) / rect.width - 0.5;
        var y = (event_y - rect.top) / rect.height - 0.5;
        face.style.setProperty("--rx", (-y * 7).toFixed(2) + "deg");
        face.style.setProperty("--ry", (x * 9).toFixed(2) + "deg");
      }
      if (console_) {
        var cr = console_.getBoundingClientRect();
        var cx = (event_x - (cr.left + cr.width / 2)) / cr.width;
        var cy = (event_y - (cr.top + cr.height / 2)) / cr.height;
        console_.style.setProperty("--cx", (-cy * 4).toFixed(2) + "deg");
        console_.style.setProperty("--cy", (cx * 6).toFixed(2) + "deg");
      }
    };

    var requestTilt = function () {
      if (tiltPending) return;
      tiltPending = true;
      window.requestAnimationFrame(paintTilt);
    };

    doc.addEventListener(
      "pointermove",
      function (event) {
        var card = event.target.closest ? event.target.closest("[data-tilt]") : null;
        if (card !== tiltActive) {
          if (tiltActive) {
            var old = tiltActive.querySelector(".step-face") || tiltActive;
            old.style.setProperty("--rx", "0deg");
            old.style.setProperty("--ry", "0deg");
          }
          tiltActive = card;
        }
        event_x = event.clientX;
        event_y = event.clientY;
        requestTilt();
      },
      { passive: true }
    );

    doc.addEventListener("pointerleave", function () {
      if (tiltActive) {
        var old = tiltActive.querySelector(".step-face") || tiltActive;
        old.style.setProperty("--rx", "0deg");
        old.style.setProperty("--ry", "0deg");
      }
      tiltActive = null;
      if (console_) {
        console_.style.setProperty("--cx", "0deg");
        console_.style.setProperty("--cy", "0deg");
      }
    });
  }

  /* ==================================================== scroll spy */

  var nav = doc.querySelector(".main-nav");
  var navLinks = nav ? nav.querySelectorAll('a[href^="#"]') : [];
  var sections = [];

  Array.prototype.forEach.call(navLinks, function (link) {
    var id = link.getAttribute("href").slice(1);
    var section = doc.getElementById(id);
    if (section) sections.push({ id: id, link: link, el: section });
  });

  if (sections.length) {
    var spyTick = false;

    var updateSpy = function () {
      spyTick = false;
      var line = window.scrollY + window.innerHeight * 0.35;
      var current = null;
      sections.forEach(function (item) {
        var top = item.el.getBoundingClientRect().top + window.scrollY;
        if (top <= line) current = item.id;
      });
      if (window.scrollY < 140) current = null;
      sections.forEach(function (item) {
        if (item.id === current) item.link.setAttribute("aria-current", "true");
        else item.link.removeAttribute("aria-current");
      });
    };

    window.addEventListener(
      "scroll",
      function () {
        if (spyTick) return;
        spyTick = true;
        window.requestAnimationFrame(updateSpy);
      },
      { passive: true }
    );
    window.addEventListener("resize", updateSpy);
    updateSpy();
  }

  /* ================================================ the handoff demo */

  var demo = doc.getElementById("handoff-demo");
  var demoButtons = doc.querySelectorAll("[data-demo-state]");
  var pauseBtn = doc.querySelector("[data-demo-pause]");
  var replayBtn = doc.querySelector("[data-demo-replay]");
  var timers = [];
  var paused = false;
  var autoPlayed = false;
  var interacted = false;

  function clearTimers() {
    timers.forEach(window.clearTimeout);
    timers = [];
  }

  function setState(state) {
    if (!demo) return;
    demo.setAttribute("data-state", state);
    Array.prototype.forEach.call(demoButtons, function (button) {
      button.setAttribute(
        "aria-pressed",
        button.getAttribute("data-demo-state") === state ? "true" : "false"
      );
    });
  }

  function play() {
    clearTimers();
    setState("before");
    if (reduce.matches) {
      setState("continued");
      return;
    }
    if (paused) return;
    timers.push(window.setTimeout(function () { setState("limit"); }, 700));
    timers.push(window.setTimeout(function () { setState("continued"); }, 1900));
  }

  function setPaused(next) {
    paused = next;
    if (!pauseBtn) return;
    pauseBtn.setAttribute("aria-pressed", paused ? "true" : "false");
    var label = pauseBtn.querySelector("span");
    if (label) label.textContent = paused ? "Resume" : "Pause";
    if (paused) clearTimers();
    else if (!interacted) play();
  }

  if (demo) {
    Array.prototype.forEach.call(demoButtons, function (button) {
      button.addEventListener("click", function () {
        interacted = true;
        clearTimers();
        setState(button.getAttribute("data-demo-state"));
      });
    });

    if (replayBtn) {
      replayBtn.addEventListener("click", function () {
        interacted = false;
        if (reduce.matches) {
          setState("continued");
          return;
        }
        play();
      });
    }

    if (pauseBtn) {
      pauseBtn.addEventListener("click", function () {
        interacted = true;
        setPaused(!paused);
      });
    }

    if (reduce.matches) {
      setState("continued");
    } else if ("IntersectionObserver" in window) {
      var demoObserver = new IntersectionObserver(
        function (entries) {
          entries.forEach(function (entry) {
            if (!entry.isIntersecting || autoPlayed) return;
            autoPlayed = true;
            play();
            demoObserver.disconnect();
          });
        },
        { threshold: 0.35 }
      );
      demoObserver.observe(demo);
    }
  }

  /* ===================================================== copy buttons */

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      return navigator.clipboard.writeText(text);
    }
    return new Promise(function (resolve, reject) {
      var area = doc.createElement("textarea");
      area.value = text;
      area.setAttribute("readonly", "");
      area.style.position = "fixed";
      area.style.opacity = "0";
      doc.body.appendChild(area);
      area.select();
      try {
        doc.execCommand("copy") ? resolve() : reject();
      } catch (error) {
        reject(error);
      } finally {
        doc.body.removeChild(area);
      }
    });
  }

  Array.prototype.forEach.call(doc.querySelectorAll("[data-copy]"), function (button) {
    var timer = null;
    var label = button.textContent;

    button.addEventListener("click", function () {
      copyText(button.getAttribute("data-copy"))
        .then(function () {
          button.textContent = "COPIED";
          button.classList.add("is-copied");
          window.clearTimeout(timer);
          timer = window.setTimeout(function () {
            button.textContent = label;
            button.classList.remove("is-copied");
          }, 1600);
        })
        .catch(function () {
          button.textContent = "FAILED";
          window.clearTimeout(timer);
          timer = window.setTimeout(function () {
            button.textContent = label;
          }, 2000);
        });
    });
  });

  /* ========================================================= clean-up */

  reduce.addEventListener("change", function (event) {
    if (event.matches) {
      if (demo) setState("continued");
      clearTimers();
    }
  });
})();
