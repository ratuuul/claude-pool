/* ------------------------------------------------------------------ */
/* Claude Pool — site behaviour                                       */
/* Small, dependency-free, no tracking.                                */
/* ------------------------------------------------------------------ */

(function () {
  "use strict";

  var doc = document;
  var reduce = window.matchMedia("(prefers-reduced-motion: reduce)");

  /* ------------------------------------------------------------ header */

  var header = doc.querySelector(".site-header");
  var onScroll = function () {
    if (!header) return;
    header.classList.toggle("is-stuck", window.scrollY > 8);
  };
  onScroll();
  window.addEventListener("scroll", onScroll, { passive: true });

  /* ------------------------------------------------------- mobile menu */

  var menuBtn = doc.querySelector(".menu-toggle");
  var menu = doc.getElementById("mobile-menu");
  var menuLinks = menu ? menu.querySelectorAll("a") : [];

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

  /* ---------------------------------------------------------- reveal */

  var reveals = doc.querySelectorAll("[data-reveal]");

  if (reduce.matches || !("IntersectionObserver" in window)) {
    Array.prototype.forEach.call(reveals, function (el) {
      el.classList.add("is-in");
    });
  } else {
    var revealObserver = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (entry) {
          if (!entry.isIntersecting) return;
          entry.target.classList.add("is-in");
          revealObserver.unobserve(entry.target);
        });
      },
      { threshold: 0.15, rootMargin: "0px 0px -8% 0px" }
    );
    Array.prototype.forEach.call(reveals, function (el) {
      revealObserver.observe(el);
    });
  }

  /* ------------------------------------------------------ hero loading */

  var loaded = false;
  function showHero() {
    if (loaded) return;
    loaded = true;
    doc.documentElement.classList.add("is-loaded");
  }

  if (reduce.matches) {
    showHero();
  } else if (doc.fonts && doc.fonts.ready) {
    var fallback = window.setTimeout(showHero, 900);
    doc.fonts.ready.then(function () {
      window.clearTimeout(fallback);
      showHero();
    });
    window.addEventListener("load", function () {
      window.setTimeout(showHero, 400);
    });
  } else {
    window.setTimeout(showHero, 300);
  }

  /* ------------------------------------------------------- scroll spy */

  var nav = doc.querySelector(".main-nav");
  var navLinks = nav ? nav.querySelectorAll('a[href^="#"]') : [];
  var sections = [];

  Array.prototype.forEach.call(navLinks, function (link) {
    var id = link.getAttribute("href").slice(1);
    var section = doc.getElementById(id);
    if (section) sections.push({ id: id, link: link, el: section });
  });

  function setCurrent(id) {
    sections.forEach(function (item) {
      if (item.id === id) item.link.setAttribute("aria-current", "true");
      else item.link.removeAttribute("aria-current");
    });
  }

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
      if (window.scrollY < 120) current = null;
      setCurrent(current);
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

  /* ------------------------------------------------------- handoff demo */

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

  /* --------------------------------------------------------- copy buttons */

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
    button.addEventListener("click", function () {
      copyText(button.getAttribute("data-copy")).then(function () {
        button.textContent = "COPIED";
        button.classList.add("is-copied");
        window.clearTimeout(timer);
        timer = window.setTimeout(function () {
          button.textContent = "COPY";
          button.classList.remove("is-copied");
        }, 1600);
      }).catch(function () {
        button.textContent = "COPY FAILED";
        window.clearTimeout(timer);
        timer = window.setTimeout(function () {
          button.textContent = "COPY";
        }, 2000);
      });
    });
  });

  /* ---------------------------------------------------------- clean-up */

  reduce.addEventListener("change", function (event) {
    if (event.matches) {
      showHero();
      Array.prototype.forEach.call(reveals, function (el) {
        el.classList.add("is-in");
      });
      if (demo) setState("continued");
      clearTimers();
    }
  });
})();
