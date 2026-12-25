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

  const CHAT_KEY = "tomato_support_chat_v1";
  const DEMO_COOLDOWN_MS = 30_000;

  function loadChatState() {
    try {
      const raw = localStorage.getItem(CHAT_KEY);
      if (raw) {
        const parsed = JSON.parse(raw);
        if (parsed && typeof parsed === "object") {
          return {
            orderId: typeof parsed.orderId === "string" ? parsed.orderId : "",
            token: typeof parsed.token === "string" ? parsed.token : "",
            lastSeedAt: typeof parsed.lastSeedAt === "number" ? parsed.lastSeedAt : 0,
            messages: Array.isArray(parsed.messages) ? parsed.messages.slice(-40) : [],
          };
        }
      }
    } catch (_err) {
      // Ignore storage errors (private mode / quota).
    }
    return { orderId: "", token: "", lastSeedAt: 0, messages: [] };
  }

  function saveChatState(state) {
    try {
      localStorage.setItem(
        CHAT_KEY,
        JSON.stringify({
          orderId: state.orderId,
          token: state.token,
          lastSeedAt: state.lastSeedAt,
          messages: state.messages.slice(-40),
        })
      );
    } catch (_err) {
      // Ignore storage errors.
    }
  }

  function initSupportChat() {
    const messagesEl = document.getElementById("chat-messages");
    const metaEl = document.getElementById("chat-meta");
    const credsEl = document.getElementById("chat-creds");
    const orderInput = document.getElementById("chat-order-id");
    const tokenInput = document.getElementById("chat-token");
    const qInput = document.getElementById("chat-question");
    const form = document.getElementById("chat-form");
    const sendBtn = document.getElementById("chat-send");
    const seedBtn = document.getElementById("chat-seed");
    const credsBtn = document.getElementById("chat-creds-toggle");
    const clearBtn = document.getElementById("chat-clear");
    if (!messagesEl || !form || !qInput || !orderInput || !tokenInput) return;

    const state = loadChatState();
    orderInput.value = state.orderId;
    tokenInput.value = state.token;

    function renderMeta() {
      if (!metaEl) return;
      metaEl.textContent = "";
      if (state.orderId && state.token) {
        metaEl.textContent = `Order: ${state.orderId} (saved locally in browser)`;
      } else {
        metaEl.textContent = "No order selected — click Demo Order or open Auth.";
      }
    }

    function renderMessages() {
      while (messagesEl.firstChild) messagesEl.removeChild(messagesEl.firstChild);
      if (state.messages.length === 0) {
        const empty = document.createElement("div");
        empty.className = "empty";
        empty.textContent = "Ask about an order via POST /api/support/ask. History stays in your browser only.";
        messagesEl.appendChild(empty);
        return;
      }

      for (const m of state.messages) {
        const card = document.createElement("div");
        card.className = `chat-msg chat-msg-${m.role}`;

        const hdr = document.createElement("div");
        hdr.className = "chat-msg-hdr";
        const roleSpan = document.createElement("span");
        roleSpan.textContent = m.role === "user" ? "YOU" : m.role === "err" ? "ERROR" : "TOMATO SUPPORT";
        hdr.appendChild(roleSpan);

        if (m.status) {
          const st = document.createElement("span");
          st.className = "pill pill-INFO";
          st.textContent = m.status;
          hdr.appendChild(st);
        }
        if (m.reason) {
          const rs = document.createElement("span");
          rs.className = `pill ${m.reason === "ON_TIME" || m.reason === "DELIVERED" ? "pill-INFO" : "pill-WARN"}`;
          rs.textContent = m.reason;
          hdr.appendChild(rs);
        }
        if (typeof m.eta === "number") {
          const eta = document.createElement("span");
          eta.textContent = `ETA ${m.eta}s`;
          hdr.appendChild(eta);
        }

        const body = document.createElement("div");
        body.className = "chat-msg-body";
        body.textContent = m.text;

        card.appendChild(hdr);
        card.appendChild(body);

        if (m.facts) {
          const det = document.createElement("details");
          det.className = "chat-facts";
          const sum = document.createElement("summary");
          sum.textContent = "grounded_facts";
          const pre = document.createElement("pre");
          pre.textContent = JSON.stringify(m.facts, null, 2);
          det.appendChild(sum);
          det.appendChild(pre);
          card.appendChild(det);
        }

        messagesEl.appendChild(card);
      }
      messagesEl.scrollTop = messagesEl.scrollHeight;
    }

    function pushMessage(msg) {
      state.messages.push(msg);
      if (state.messages.length > 40) state.messages.shift();
      saveChatState(state);
      renderMessages();
    }

    orderInput.addEventListener("input", () => {
      state.orderId = orderInput.value.trim();
      saveChatState(state);
      renderMeta();
    });
    tokenInput.addEventListener("input", () => {
      state.token = tokenInput.value.trim();
      saveChatState(state);
      renderMeta();
    });

    if (credsBtn && credsEl) {
      credsBtn.addEventListener("click", () => {
        credsEl.hidden = !credsEl.hidden;
        credsBtn.classList.toggle("active", !credsEl.hidden);
      });
    }

    if (clearBtn) {
      clearBtn.addEventListener("click", () => {
        state.messages = [];
        saveChatState(state);
        renderMessages();
      });
    }

    if (seedBtn) {
      let seedInFlight = false;
      let cooldownTimer = null;

      function updateSeedButton() {
        const remainingMs = state.lastSeedAt + DEMO_COOLDOWN_MS - Date.now();
        if (seedInFlight) {
          seedBtn.disabled = true;
          seedBtn.textContent = "Seeding...";
          return;
        }
        if (remainingMs > 0) {
          const secs = Math.ceil(remainingMs / 1000);
          seedBtn.disabled = true;
          seedBtn.textContent = `Wait ${secs}s`;
          if (!cooldownTimer) {
            cooldownTimer = window.setInterval(() => {
              const left = state.lastSeedAt + DEMO_COOLDOWN_MS - Date.now();
              if (left <= 0) {
                window.clearInterval(cooldownTimer);
                cooldownTimer = null;
                updateSeedButton();
              } else {
                seedBtn.textContent = `Wait ${Math.ceil(left / 1000)}s`;
              }
            }, 500);
          }
          return;
        }
        seedBtn.disabled = false;
        seedBtn.textContent = state.orderId ? "New Demo" : "Demo Order";
      }

      updateSeedButton();

      seedBtn.addEventListener("click", async () => {
        if (seedInFlight) return;
        const remainingMs = state.lastSeedAt + DEMO_COOLDOWN_MS - Date.now();
        if (remainingMs > 0) {
          updateSeedButton();
          return;
        }
        seedInFlight = true;
        state.lastSeedAt = Date.now();
        saveChatState(state);
        updateSeedButton();
        try {
          const actorsRes = await fetch("/api/eval/actors", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              riders: 1,
              restaurants: 1,
              customers: 1,
              near: { lat: 12.9716, lng: 77.5946 },
              rider_capacity: 2,
            }),
          });
          if (!actorsRes.ok) {
            const errTxt = await actorsRes.text();
            pushMessage({
              role: "err",
              text: actorsRes.status === 404
                ? "Eval hooks disabled — paste an Order ID and JWT under Auth."
                : `Demo seed failed (${actorsRes.status}): ${errTxt}`,
            });
            return;
          }
          const actors = await actorsRes.json();
          const cust = actors.customers[0];
          const rest = actors.restaurants[0];
          const idemKey =
            typeof crypto !== "undefined" && crypto.randomUUID
              ? crypto.randomUUID()
              : `demo-${Date.now()}-${Math.random().toString(16).slice(2)}`;
          const orderRes = await fetch("/api/orders", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${cust.token}`,
              "Idempotency-Key": idemKey,
            },
            body: JSON.stringify({
              restaurant_id: rest.id,
              items: [{ name: "Margherita Pizza", qty: 1, price: 299.0 }],
              dropoff: { lat: 12.978, lng: 77.602 },
            }),
          });
          if (!orderRes.ok) {
            pushMessage({
              role: "err",
              text: `Order creation failed (${orderRes.status}): ${await orderRes.text()}`,
            });
            return;
          }
          const order = await orderRes.json();
          state.orderId = order.id;
          state.token = cust.token;
          orderInput.value = order.id;
          tokenInput.value = cust.token;
          saveChatState(state);
          renderMeta();
          pushMessage({
            role: "bot",
            status: order.status,
            text: `Seeded demo order ${order.id} (total ${order.total}). Try asking "Where is my order?" or "Why is it late?".`,
          });
        } catch (err) {
          pushMessage({ role: "err", text: `Network error: ${err}` });
        } finally {
          seedInFlight = false;
          updateSeedButton();
        }
      });
    }

    async function askQuestion(question) {
      const q = question.trim();
      if (!q) return;
      if (!state.orderId || !state.token) {
        if (credsEl) credsEl.hidden = false;
        pushMessage({
          role: "err",
          text: "Click Demo Order or enter an Order UUID and Bearer JWT under Auth first.",
        });
        return;
      }

      pushMessage({ role: "user", text: q });
      qInput.value = "";
      if (sendBtn) sendBtn.disabled = true;

      try {
        const res = await fetch("/api/support/ask", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${state.token}`,
          },
          body: JSON.stringify({ order_id: state.orderId, question: q }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          const msg =
            data && data.error && data.error.message
              ? `${data.error.code}: ${data.error.message}`
              : `Request failed (${res.status})`;
          pushMessage({ role: "err", text: msg });
          return;
        }
        pushMessage({
          role: "bot",
          text: data.answer || "(no answer)",
          status: data.order_status,
          reason: data.delay_reason,
          eta: data.eta_seconds,
          facts: data.grounded_facts,
        });
      } catch (err) {
        pushMessage({ role: "err", text: `Network error: ${err}` });
      } finally {
        if (sendBtn) sendBtn.disabled = false;
      }
    }

    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      void askQuestion(qInput.value);
    });

    document.querySelectorAll("[data-prompt]").forEach((chip) => {
      chip.addEventListener("click", () => {
        void askQuestion(chip.getAttribute("data-prompt") || "");
      });
    });

    renderMeta();
    renderMessages();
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
    initSupportChat();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
