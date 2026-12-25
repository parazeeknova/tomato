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

  function renderLineGraph(svgId, values, palette, unitLabel, maxValId) {
    const svg = document.getElementById(svgId);
    if (!svg) return;
    while (svg.firstChild) svg.removeChild(svg.firstChild);

    const w = 600;
    const h = 148;
    const padX = 10;
    const padTop = 16;
    const padBottom = 14;
    const innerW = w - 2 * padX;
    const innerH = h - padTop - padBottom;
    const maxVal = Math.max(1, ...values) * 1.1;

    const maxEl = document.getElementById(maxValId);
    if (maxEl) {
      const latest = values.length ? values[values.length - 1] : 0;
      const peak = values.length ? Math.max(...values) : 0;
      maxEl.textContent = `now ${latest.toFixed(1)} ${unitLabel} · peak ${peak.toFixed(1)} ${unitLabel}`;
    }

    for (let i = 0; i <= 3; i++) {
      const y = padTop + (innerH * i) / 3;
      svg.appendChild(
        el("line", {
          x1: padX,
          y1: y,
          x2: w - padX,
          y2: y,
          stroke: "var(--grid)",
          "stroke-width": i === 3 ? 2 : 1,
        })
      );
    }

    if (values.length === 0) return;

    const offset =
      values.length < MAX_POINTS
        ? (innerW * (MAX_POINTS - values.length)) / (MAX_POINTS - 1)
        : 0;

    const pts = values.map((v, i) => {
      const x =
        values.length === 1
          ? w - padX
          : padX + offset + (innerW * i) / (MAX_POINTS - 1);
      const ratio = Math.min(1, Math.max(0, v / maxVal));
      const y = padTop + innerH - ratio * innerH;
      return [x, y];
    });

    const lineD = pts
      .map(([x, y], i) => `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`)
      .join(" ");
    const first = pts[0];
    const last = pts[pts.length - 1];
    const baseline = padTop + innerH;
    const areaD = `${lineD} L${last[0].toFixed(1)},${baseline} L${first[0].toFixed(1)},${baseline} Z`;

    // Soft translucent area under line
    svg.appendChild(
      el("path", {
        d: areaD,
        fill: palette.main,
        opacity: "0.18",
      })
    );
    // Subtle 3D hard drop shadow beneath the line
    const shadowD = pts
      .map(([x, y], i) => `${i === 0 ? "M" : "L"}${(x + 2).toFixed(1)},${(y + 3).toFixed(1)}`)
      .join(" ");
    svg.appendChild(
      el("path", {
        d: shadowD,
        fill: "none",
        stroke: "var(--shadow-3d)",
        "stroke-width": 2.4,
        "stroke-linejoin": "round",
        "stroke-linecap": "round",
        opacity: "0.55",
      })
    );
    // Crisp foreground line
    svg.appendChild(
      el("path", {
        d: lineD,
        fill: "none",
        stroke: palette.hi,
        "stroke-width": 2.4,
        "stroke-linejoin": "round",
        "stroke-linecap": "round",
      })
    );
    // Square pixel endpoint marker
    svg.appendChild(
      el("rect", {
        x: (last[0] - 3.5).toFixed(1),
        y: (last[1] - 3.5).toFixed(1),
        width: 7,
        height: 7,
        fill: palette.hi,
        stroke: palette.lo,
        "stroke-width": 1.5,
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
    renderLineGraph(
      "spark-rps",
      rpsHistory,
      { main: "var(--red)", hi: "var(--red-hi)", lo: "var(--red-lo)" },
      "req/s",
      "spark-rps-meta"
    );
    renderLineGraph(
      "spark-lat",
      latHistory,
      { main: "var(--green)", hi: "var(--green-hi)", lo: "var(--green-lo)" },
      "ms",
      "spark-lat-meta"
    );
  }

  function init() {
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

    pushSampleFromStats();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
