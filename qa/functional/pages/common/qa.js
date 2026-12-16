// Shared page-side assertion helpers for Secro functional tests.
// Served by the test harness at /__qa/qa.js.
(() => {
  function make(target) {
    target.checks = target.checks || [];
    target.done = false;
    target.check = (name, ok, got, expected) => {
      target.checks.push({
        name,
        ok: !!ok,
        got: got === undefined ? "" : String(got),
        expected: expected === undefined ? "" : String(expected),
      });
    };
    target.eq = (name, got, expected) => {
      target.check(name, Object.is(got, expected), JSON.stringify(got), JSON.stringify(expected));
    };
    target.rect = (selector) => {
      const element = document.querySelector(selector);
      if (!element) {
        return null;
      }
      const box = element.getBoundingClientRect();
      return [Math.round(box.left), Math.round(box.top), Math.round(box.width), Math.round(box.height)];
    };
    target.eqRect = (name, selector, expected, tolerance = 1) => {
      const actual = target.rect(selector);
      const ok = actual !== null && actual.every((value, index) => Math.abs(value - expected[index]) <= tolerance);
      target.check(name, ok, JSON.stringify(actual), JSON.stringify(expected));
    };
    target.finish = () => {
      target.done = true;
    };
    return target;
  }

  const errors = [];
  window.addEventListener("error", (event) => {
    errors.push("error: " + (event.message || event.error));
  });
  window.addEventListener("unhandledrejection", (event) => {
    errors.push("rejection: " + String(event.reason));
  });

  const qa = make({ errors, skipped: null });
  qa.section = () => make({ checks: [] });
  qa.finishPage = () => {
    qa.check("no-js-errors", errors.length === 0, errors.join(" | "), "");
    qa.finish();
  };
  qa.skip = (reason) => {
    qa.skipped = String(reason);
    qa.done = true;
  };
  qa.sleep = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
  qa.raf = () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));

  window.__qa = qa;
})();
