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

    svg.appendChild(el("path", { d: areaD, fill: palette.main, opacity: "0.18" }));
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

  const CHAT_KEY = "tomato_support_chat_v2";
  const NEW_ORDER_COOLDOWN_MS = 30_000;

  function loadChatState() {
    try {
      const raw = localStorage.getItem(CHAT_KEY);
      if (raw) {
        const p = JSON.parse(raw);
        if (p && typeof p === "object") {
          return {
            token: typeof p.token === "string" ? p.token : "",
            email: typeof p.email === "string" ? p.email : "",
            restaurantId: typeof p.restaurantId === "string" ? p.restaurantId : "",
            orderId: typeof p.orderId === "string" ? p.orderId : "",
            lastOrderAt: typeof p.lastOrderAt === "number" ? p.lastOrderAt : 0,
            messages: Array.isArray(p.messages) ? p.messages.slice(-40) : [],
          };
        }
      }
    } catch (_err) {
      // Ignore storage errors.
    }
    return { token: "", email: "", restaurantId: "", orderId: "", lastOrderAt: 0, messages: [] };
  }

  function saveChatState(state) {
    try {
      localStorage.setItem(
        CHAT_KEY,
        JSON.stringify({
          token: state.token,
          email: state.email,
          restaurantId: state.restaurantId,
          orderId: state.orderId,
          lastOrderAt: state.lastOrderAt,
          messages: state.messages.slice(-40),
        })
      );
    } catch (_err) {
      // Ignore storage errors.
    }
  }

  function initSupportChat() {
    const loginView = document.getElementById("chat-login-view");
    const appView = document.getElementById("chat-app-view");
    const loginForm = document.getElementById("chat-login-form");
    const loginEmail = document.getElementById("login-email");
    const loginPassword = document.getElementById("login-password");
    const loginFill = document.getElementById("login-fill");
    const loginSubmit = document.getElementById("login-submit");
    const loginError = document.getElementById("login-error");
    const clearBtn = document.getElementById("chat-clear");
    const logoutBtn = document.getElementById("chat-logout");
    const orderSelect = document.getElementById("chat-order-select");
    const refreshBtn = document.getElementById("chat-refresh");
    const newOrderBtn = document.getElementById("chat-new-order");
    const metaEl = document.getElementById("chat-meta");
    const messagesEl = document.getElementById("chat-messages");
    const qInput = document.getElementById("chat-question");
    const form = document.getElementById("chat-form");
    const tryBtn = document.getElementById("chat-try");
    const sendBtn = document.getElementById("chat-send");
    if (!loginView || !appView || !loginForm || !messagesEl || !form || !orderSelect) return;

    const state = loadChatState();
    let newOrderInFlight = false;
    let cooldownTimer = null;
    let sessionEpoch = 0;

    function resetOrderSelect(label) {
      while (orderSelect.firstChild) orderSelect.removeChild(orderSelect.firstChild);
      if (label) {
        const opt = document.createElement("option");
        opt.value = "";
        opt.textContent = label;
        orderSelect.appendChild(opt);
      }
    }

    function showLoginError(msg) {
      if (!loginError) return;
      loginError.textContent = msg;
      loginError.hidden = !msg;
    }

    function updateAuthUI() {
      const authed = Boolean(state.token);
      loginView.hidden = authed;
      appView.hidden = !authed;
      if (clearBtn) clearBtn.hidden = !authed;
      if (logoutBtn) logoutBtn.hidden = !authed;
      if (metaEl) {
        metaEl.textContent = authed
          ? `${state.email || "authenticated"} · local history only`
          : "Sign in to load your orders.";
      }
    }

    function renderMessages() {
      while (messagesEl.firstChild) messagesEl.removeChild(messagesEl.firstChild);
      if (state.messages.length === 0) {
        const empty = document.createElement("div");
        empty.className = "empty";
        empty.textContent = "Select an order and ask about its status, payment, rider, ETA, or delays.";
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

    function updateNewOrderButton() {
      if (!newOrderBtn) return;
      const remainingMs = state.lastOrderAt + NEW_ORDER_COOLDOWN_MS - Date.now();
      if (newOrderInFlight) {
        newOrderBtn.disabled = true;
        newOrderBtn.textContent = "Creating...";
        return;
      }
      if (remainingMs > 0) {
        newOrderBtn.disabled = true;
        newOrderBtn.textContent = `Wait ${Math.ceil(remainingMs / 1000)}s`;
        if (!cooldownTimer) {
          cooldownTimer = window.setInterval(() => {
            const left = state.lastOrderAt + NEW_ORDER_COOLDOWN_MS - Date.now();
            if (left <= 0) {
              window.clearInterval(cooldownTimer);
              cooldownTimer = null;
              updateNewOrderButton();
            } else {
              newOrderBtn.textContent = `Wait ${Math.ceil(left / 1000)}s`;
            }
          }, 500);
        }
        return;
      }
      newOrderBtn.disabled = false;
      newOrderBtn.textContent = "New Order";
    }

    function forceLogout(reason) {
      sessionEpoch += 1;
      newOrderInFlight = false;
      state.token = "";
      state.email = "";
      state.orderId = "";
      state.restaurantId = "";
      state.messages = [];
      saveChatState(state);
      resetOrderSelect("");
      if (sendBtn) sendBtn.disabled = false;
      if (tryBtn) tryBtn.disabled = false;
      updateNewOrderButton();
      updateAuthUI();
      renderMessages();
      showLoginError(reason || "");
    }

    async function loadOrders() {
      if (!state.token) return;
      const myEpoch = sessionEpoch;
      const myToken = state.token;
      resetOrderSelect("Loading orders...");
      try {
        const res = await fetch("/api/orders", {
          headers: { Authorization: `Bearer ${myToken}` },
        });
        if (myEpoch !== sessionEpoch) return;
        if (res.status === 401) {
          forceLogout("Session expired — please sign in again.");
          return;
        }
        if (!res.ok) {
          resetOrderSelect("Could not load orders — click ↻");
          return;
        }
        const data = await res.json();
        if (myEpoch !== sessionEpoch) return;
        const orders = Array.isArray(data.orders) ? data.orders : [];
        resetOrderSelect("");

        if (orders.length === 0) {
          resetOrderSelect("No orders yet — click New Order");
          state.orderId = "";
          saveChatState(state);
          return;
        }

        let found = false;
        for (const o of orders) {
          const opt = document.createElement("option");
          opt.value = o.id;
          const shortId = String(o.id).slice(0, 8);
          opt.textContent = `${shortId} · ${o.status} · ${o.payment_status} · ₹${Number(o.total).toFixed(0)}`;
          if (o.id === state.orderId) {
            opt.selected = true;
            found = true;
          }
          orderSelect.appendChild(opt);
        }
        if (!found) {
          state.orderId = orders[0].id;
          orderSelect.value = state.orderId;
          saveChatState(state);
        }
      } catch (_err) {
        if (myEpoch === sessionEpoch) {
          resetOrderSelect("Could not load orders — click ↻");
        }
      }
    }

    orderSelect.addEventListener("change", () => {
      state.orderId = orderSelect.value;
      saveChatState(state);
    });

    if (loginFill) {
      loginFill.addEventListener("click", () => {
        loginEmail.value = "demo@tomato.live";
        loginPassword.value = "tomato-demo-2026";
        showLoginError("");
      });
    }

    loginForm.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      showLoginError("");
      const email = loginEmail.value.trim();
      const password = loginPassword.value;
      if (loginSubmit) loginSubmit.disabled = true;
      try {
        const res = await fetch("/api/auth/login", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ email, password }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          const msg =
            data && data.error && data.error.message
              ? data.error.message
              : `Sign in failed (${res.status})`;
          showLoginError(msg);
          return;
        }
        sessionEpoch += 1;
        state.token = data.token;
        state.email = data.email;
        state.restaurantId = data.demo_restaurant_id || "";
        state.orderId = data.default_order_id || "";
        saveChatState(state);
        resetOrderSelect("Loading orders...");
        updateAuthUI();
        renderMessages();
        await loadOrders();
      } catch (err) {
        showLoginError(`Network error: ${err}`);
      } finally {
        if (loginSubmit) loginSubmit.disabled = false;
      }
    });

    if (logoutBtn) {
      logoutBtn.addEventListener("click", () => forceLogout(""));
    }

    if (clearBtn) {
      clearBtn.addEventListener("click", () => {
        state.messages = [];
        saveChatState(state);
        renderMessages();
      });
    }

    if (refreshBtn) {
      refreshBtn.addEventListener("click", () => {
        void loadOrders();
      });
    }

    if (newOrderBtn) {
      updateNewOrderButton();
      newOrderBtn.addEventListener("click", async () => {
        if (newOrderInFlight || !state.token) return;
        const left = state.lastOrderAt + NEW_ORDER_COOLDOWN_MS - Date.now();
        if (left > 0) {
          updateNewOrderButton();
          return;
        }
        if (!state.restaurantId) {
          pushMessage({ role: "err", text: "No demo restaurant configured — please log out and sign in again." });
          return;
        }
        newOrderInFlight = true;
        const myEpoch = sessionEpoch;
        const myToken = state.token;
        const myRestaurantId = state.restaurantId;
        state.lastOrderAt = Date.now();
        saveChatState(state);
        updateNewOrderButton();
        try {
          const idemKey =
            typeof crypto !== "undefined" && crypto.randomUUID
              ? crypto.randomUUID()
              : `ui-${Date.now()}-${Math.random().toString(16).slice(2)}`;
          const res = await fetch("/api/orders", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${myToken}`,
              "Idempotency-Key": idemKey,
            },
            body: JSON.stringify({
              restaurant_id: myRestaurantId,
              items: [{ name: "Margherita Pizza", qty: 1, price: 299.0 }],
              dropoff: { lat: 12.978, lng: 77.602 },
            }),
          });
          if (myEpoch !== sessionEpoch) return;
          if (res.status === 401) {
            forceLogout("Session expired — please sign in again.");
            return;
          }
          if (!res.ok) {
            const errData = await res.json().catch(() => ({}));
            if (myEpoch !== sessionEpoch) return;
            pushMessage({
              role: "err",
              text: (errData.error && errData.error.message) || `Order failed (${res.status})`,
            });
            return;
          }
          const order = await res.json();
          if (myEpoch !== sessionEpoch) return;
          state.orderId = order.id;
          saveChatState(state);
          await loadOrders();
          if (myEpoch !== sessionEpoch) return;
          pushMessage({
            role: "bot",
            status: order.status,
            text: `Created order ${order.id} (total ₹${order.total}). Click Try or ask about it.`,
          });
        } catch (err) {
          if (myEpoch === sessionEpoch) {
            pushMessage({ role: "err", text: `Network error: ${err}` });
          }
        } finally {
          if (myEpoch === sessionEpoch) {
            newOrderInFlight = false;
            updateNewOrderButton();
          }
        }
      });
    }

    function createLoadingBubble() {
      const card = document.createElement("div");
      card.className = "chat-msg chat-msg-bot chat-msg-loading";
      card.setAttribute("aria-live", "polite");

      const row = document.createElement("div");
      row.className = "chat-loading-row";

      const svg = document.createElementNS(SVG_NS, "svg");
      svg.setAttribute("viewBox", "0 0 12 12");
      svg.setAttribute("width", "18");
      svg.setAttribute("height", "18");
      svg.setAttribute("shape-rendering", "crispEdges");
      svg.setAttribute("class", "tomato-spinner");
      svg.setAttribute("aria-hidden", "true");

      const parts = [
        [5, 0, 2, 1, "#2d6a4f"],
        [2, 1, 2, 1, "#2d6a4f"],
        [5, 1, 2, 1, "#52b788"],
        [8, 1, 2, 1, "#2d6a4f"],
        [2, 2, 8, 1, "#2d6a4f"],
        [2, 3, 8, 1, "#2b1d1e"],
        [1, 4, 10, 6, "#e63946"],
        [3, 4, 2, 2, "#ff7b86"],
        [9, 5, 2, 5, "#b51d2a"],
        [3, 10, 6, 1, "#b51d2a"],
      ];
      for (const [x, y, w, h, fill] of parts) {
        const r = document.createElementNS(SVG_NS, "rect");
        r.setAttribute("x", String(x));
        r.setAttribute("y", String(y));
        r.setAttribute("width", String(w));
        r.setAttribute("height", String(h));
        r.setAttribute("fill", fill);
        svg.appendChild(r);
      }

      const txt = document.createElement("span");
      txt.className = "chat-loading-text";
      txt.textContent = "Answering...";

      row.appendChild(svg);
      row.appendChild(txt);
      card.appendChild(row);
      return card;
    }

    async function askQuestion(question) {
      const q = question.trim();
      if (!q || !state.token) return;
      if (!state.orderId) {
        pushMessage({ role: "err", text: "Select an order from the dropdown or click New Order." });
        return;
      }

      const myEpoch = sessionEpoch;
      const myToken = state.token;
      const myOrderId = state.orderId;
      pushMessage({ role: "user", text: q });
      const loadingEl = createLoadingBubble();
      messagesEl.appendChild(loadingEl);
      messagesEl.scrollTop = messagesEl.scrollHeight;
      if (qInput) qInput.value = "";
      if (sendBtn) sendBtn.disabled = true;
      if (tryBtn) tryBtn.disabled = true;

      try {
        const res = await fetch("/api/support/ask", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${myToken}`,
          },
          body: JSON.stringify({ order_id: myOrderId, question: q }),
        });
        if (myEpoch !== sessionEpoch) return;
        if (res.status === 401) {
          forceLogout("Session expired — please sign in again.");
          return;
        }
        const data = await res.json().catch(() => ({}));
        if (myEpoch !== sessionEpoch) return;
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
        if (myEpoch === sessionEpoch) {
          pushMessage({ role: "err", text: `Network error: ${err}` });
        }
      } finally {
        if (loadingEl.parentNode) loadingEl.parentNode.removeChild(loadingEl);
        if (myEpoch === sessionEpoch) {
          if (sendBtn) sendBtn.disabled = false;
          if (tryBtn) tryBtn.disabled = false;
        }
      }
    }

    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      void askQuestion(qInput ? qInput.value : "");
    });

    if (tryBtn) {
      tryBtn.addEventListener("click", () => {
        const id = state.orderId || "my current order";
        void askQuestion(`Tell me about order ${id} — where is it, what is its status, and is it late?`);
      });
    }

    document.querySelectorAll("[data-prompt]").forEach((chip) => {
      chip.addEventListener("click", () => {
        void askQuestion(chip.getAttribute("data-prompt") || "");
      });
    });

    updateAuthUI();
    renderMessages();
    if (state.token) {
      void loadOrders();
    }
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
