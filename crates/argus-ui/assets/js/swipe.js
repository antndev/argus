(() => {
  const phone = matchMedia("(max-width: 820px)");
  const reduced = matchMedia("(prefers-reduced-motion: reduce)");
  const edge = 24;
  const slop = 10;
  const response = 0.35;
  let drag = null;
  let stop = null;
  let current = 0;

  const project = (velocity, rate = 0.998) => ((velocity / 1000) * rate) / (1 - rate);

  function spring(from, to, velocity, frame, done) {
    const omega = (2 * Math.PI) / response;
    const c1 = from - to;
    const c2 = velocity + omega * c1;
    const start = performance.now();
    let id = 0;
    const step = (now) => {
      const t = (now - start) / 1000;
      const decay = Math.exp(-omega * t);
      const x = to + (c1 + c2 * t) * decay;
      const v = (c2 - omega * (c1 + c2 * t)) * decay;
      if (Math.abs(x - to) < 0.5 && Math.abs(v) < 20) {
        frame(to);
        done();
        return;
      }
      frame(x);
      id = requestAnimationFrame(step);
    };
    id = requestAnimationFrame(step);
    return () => cancelAnimationFrame(id);
  }

  function view() {
    const split = document.querySelector(".split.has-detail");
    const detail = split && split.querySelector(":scope > .split-detail");
    const list = split && split.querySelector(":scope > .split-list");
    const back = split && split.querySelector(".back");
    return detail && list && back ? { split, detail, list, target: back.getAttribute("href") } : null;
  }

  function place(v, x) {
    current = x;
    const width = v.detail.clientWidth;
    v.detail.style.transform = `translate3d(${x}px, 0, 0)`;
    v.list.style.transform = `translate3d(${(x / width - 1) * 30}%, 0, 0)`;
  }

  function reset(v) {
    current = 0;
    v.split.classList.remove("peeking");
    v.detail.style.transform = "";
    v.list.style.transform = "";
  }

  function leave(v, from, velocity) {
    if (reduced.matches) {
      reset(v);
      location.hash = v.target;
      return;
    }
    stop = spring(from, v.detail.clientWidth, velocity, (x) => place(v, x), () => {
      stop = null;
      if (v.split.isConnected) location.hash = v.target;
      setTimeout(() => reset(v), 100);
    });
  }

  function settle(v, from, velocity) {
    stop = spring(from, 0, velocity, (x) => place(v, x), () => {
      stop = null;
      reset(v);
    });
  }

  document.addEventListener(
    "pointerdown",
    (e) => {
      if (!phone.matches || e.pointerType !== "touch") return;
      const v = view();
      if (!v || e.clientX - current > edge || (!stop && e.clientX > edge)) return;
      if (stop) {
        stop();
        stop = null;
        drag = { v, id: e.pointerId, x0: e.clientX - current - slop, y0: e.clientY, x: current, live: true, history: [] };
        return;
      }
      drag = { v, id: e.pointerId, x0: e.clientX, y0: e.clientY, x: 0, live: false, history: [] };
    },
    { passive: true },
  );

  document.addEventListener(
    "pointermove",
    (e) => {
      if (!drag || e.pointerId !== drag.id) return;
      const dx = e.clientX - drag.x0;
      const dy = e.clientY - drag.y0;
      if (!drag.live) {
        if (Math.abs(dy) > slop && Math.abs(dy) > dx) {
          drag = null;
          return;
        }
        if (dx < slop) return;
        drag.live = true;
        drag.v.split.classList.add("peeking");
      }
      drag.x = Math.max(0, dx - slop);
      place(drag.v, drag.x);
      drag.history.push([e.timeStamp, drag.x]);
      if (drag.history.length > 5) drag.history.shift();
    },
    { passive: true },
  );

  const release = (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const { v, x, live, history } = drag;
    drag = null;
    if (!live) return;
    const first = history[0];
    const last = history[history.length - 1];
    const velocity = e.type === "pointerup" && first && last[0] > first[0] ? ((last[1] - first[1]) / (last[0] - first[0])) * 1000 : 0;
    if (e.type === "pointerup" && x + project(velocity) > v.detail.clientWidth / 2) leave(v, x, velocity);
    else settle(v, x, velocity);
  };
  document.addEventListener("pointerup", release);
  document.addEventListener("pointercancel", release);

  document.addEventListener("click", (e) => {
    if (!phone.matches || stop || !(e.target instanceof Element) || !e.target.closest(".back")) return;
    const v = view();
    if (!v) return;
    e.preventDefault();
    v.split.classList.add("peeking");
    leave(v, 0, 0);
  });
})();
