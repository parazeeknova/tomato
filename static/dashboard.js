(() => {
  "use strict";

  const MAX_POINTS = 30;
  const rpsHistory = [];
  const latHistory = [];
  let paused = false;
  let activeLevel = "ALL";

  const SVG_NS = "http://www.w3.org/2000/svg";

  function el(tag, attrs) {
    const node = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) {
      node.setAttribute(k, String(v));
    }
    return node;
  }

  function renderSpark(svgId, values, color, unitLabel, maxValId) {
    const svg = document.getElementById(svgId);
    if (!svg) return;
    while (svg.firstChild) svg.removeChild(svg.firstChild);

    const w = 600;
    const h = 130;
    const padX = 8;
    const padY = 14;
    const maxVal = Math.max(1, ...values);

    const maxEl = document.getElementById(maxValId);
    if (maxEl) {
      const latest = values.length ? values[values.length - 1] : 0;
      maxEl.textContent = `now ${latest.toFixed(1)} ${unitLabel} · peak ${maxVal.toFixed(1)} ${unitLabel}`;
    }

    // Horizontal grid lines
    for (let i = 0; i <= 3; i++) {
      const y = padY + ((h - 2 * padY) * i) / 3;
      svg.appendChild(
        el("line", {
          x1: padX,
          y1: y,
          x2: w - padX,
          y2: y,
          stroke: "var(--grid)",
          "stroke-width": 1,
        })
      );
    }

    if (values.length === 0) return;

    const pts = values.map((v, i) => {
      const x =
        values.length === 1
          ? w - padX
          : padX + ((w - 2 * padX) * i) / (MAX_POINTS - 1);
      const ratio = Math.min(1, v / maxVal);
      const y = h - padY - ratio * (h - 2 * padY);
      return [x, y];
    });

    // Pad curve to the right when fewer than MAX_POINTS exist
    const offset =
      values.length < MAX_POINTS
        ? ((w - 2 * padX) * (MAX_POINTS - values.length)) / (MAX_POINTS - 1)
        : 0;
    const shifted = pts.map(([x, y]) => [x + offset, y]);

    const lineD = shifted
      .map(([x, y], i) => `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`)
      .join(" ");
    const first = shifted[0];
    const last = shifted[shifted.length - 1];
    const areaD = `${lineD} L${last[0].toFixed(1)},${h - padY} L${first[0].toFixed(1)},${h - padY} Z`;

    svg.appendChild(
      el("path", {
        d: areaD,
        fill: color,
        opacity: "0.16",
      })
    );
    svg.appendChild(
      el("path", {
        d: lineD,
        fill: "none",
        stroke: color,
        "stroke-width": 2.2,
        "stroke-linejoin": "round",
        "stroke-linecap": "round",
      })
    );
    svg.appendChild(
      el("circle", {
        cx: last[0].toFixed(1),
        cy: last[1].toFixed(1),
        r: 3.5,
        fill: color,
      })
    );
  }

  function pushSampleFromStats() {
    const marker = document.getElementById("stats-telemetry");
    if (!marker) return;
    const rps = Number.parseFloat(marker.dataset.rps || "0");
    const avgMs = Number.parseFloat(marker.dataset.avgMs || "0");
    if (Number.isFinite(rps)) {
      rpsHistory.push(rps);
      if (rpsHistory.length > MAX_POINTS) rpsHistory.shift();
    }
    if (Number.isFinite(avgMs)) {
      latHistory.push(avgMs);
      if (latHistory.length > MAX_POINTS) latHistory.shift();
    }
    renderSpark("spark-rps", rpsHistory, "var(--red)", "req/s", "spark-rps-meta");
    renderSpark("spark-lat", latHistory, "var(--green)", "ms", "spark-lat-meta");
  }

  document.body.addEventListener("htmx:afterSwap", (ev) => {
    if (ev.detail && ev.detail.target && ev.detail.target.id === "stats-region") {
      pushSampleFromStats();
    }
  });

  document.body.addEventListener("htmx:beforeRequest", (ev) => {
    const elt = ev.detail && ev.detail.elt;
    if (paused && elt && (elt.id === "stats-region" || elt.id === "logs-region")) {
      ev.preventDefault();
    }
  });

  // Level filter buttons for live logs
  document.addEventListener("click", (ev) => {
    const target = ev.target;
    if (!(target instanceof HTMLElement)) return;

    if (target.dataset.level) {
      activeLevel = target.dataset.level;
      document
        .querySelectorAll("[data-level]")
        .forEach((b) => b.classList.toggle("active", b === target));
      const logsRegion = document.getElementById("logs-region");
      if (logsRegion && window.htmx) {
        const url = `/dashboard/logs?level=${encodeURIComponent(activeLevel)}`;
        logsRegion.setAttribute("hx-get", url);
        window.htmx.process(logsRegion);
        window.htmx.ajax("GET", url, { target: "#logs-region", swap: "innerHTML" });
      }
      return;
    }

    if (target.id === "toggle-pause") {
      paused = !paused;
      target.textContent = paused ? "Resume" : "Pause";
      target.classList.toggle("active", paused);
    }
  });

  // Initial render from SSR data
  pushSampleFromStats();
})();
