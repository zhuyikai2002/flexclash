/* ==========================================================================
   mihomo 控制面板 — 前端逻辑

   刻意保持零依赖、无框架。理由：面板要能 `python3 mihomo-panel.py` 直接
   跑起来给任何人用，引入构建链或框架就多一层"为什么打不开"的排查成本。

   两点值得说明：
   1) 启停请求可能阻塞到 90s（内核启停本身就是慢操作），所以用 fetch 而不
      是表单提交，并且期间禁用按钮——否则用户会连点三次，起三个进程。
   2) 速率曲线保留 60 个采样点，采样间隔 1s，恰好一分钟。
   ========================================================================== */

'use strict';

const $ = (id) => document.getElementById(id);

const POLL_MS = 1000;      // 状态轮询
const CHART_N = 60;        // 曲线采样点数
let   chartDown = [];
let   chartUp   = [];
let   poller    = null;
let   busy      = false;   // 启停进行中

/* ── 工具 ──────────────────────────────────────────────────── */

/** 人类可读的速率。1024 进制，符号在前，与 macOS 网络活动监视器一致。 */
function fmtRate(bytesPerSec) {
  const v = Number(bytesPerSec);
  // 内核重启会让计数器归零，这两次采样之间的差分是负数。显示 "-5 B/s"
  // 毫无意义，一律当 0 处理。
  if (!Number.isFinite(v) || v <= 0) return '0 B/s';
  if (v < 1024) return v.toFixed(0) + ' B/s';
  if (v < 1048576) return (v / 1024).toFixed(1) + ' KB/s';
  if (v < 1073741824) return (v / 1048576).toFixed(1) + ' MB/s';
  return (v / 1073741824).toFixed(2) + ' GB/s';
}

/** 累计字节数。 */
function fmtBytes(b) {
  const v = Number(b);
  if (!Number.isFinite(v) || v <= 0) return '0 B';
  if (v < 1024) return v.toFixed(0) + ' B';
  if (v < 1048576) return (v / 1024).toFixed(1) + ' KB';
  if (v < 1073741824) return (v / 1048576).toFixed(1) + ' MB';
  return (v / 1073741824).toFixed(2) + ' GB';
}

let toastTimer = null;
function toast(msg, isErr) {
  const el = $('toast');
  el.textContent = msg;
  el.classList.toggle('err', !!isErr);
  el.classList.remove('hidden');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.add('hidden'), isErr ? 8000 : 3200);
}

async function api(path, opts) {
  const res = await fetch(path, opts);
  let data;
  try {
    data = await res.json();
  } catch {
    throw new Error(`HTTP ${res.status}：返回的不是 JSON`);
  }
  if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

/* ── 状态渲染 ──────────────────────────────────────────────── */

function render(st) {
  const dot = $('dot');
  const power = $('power');

  // 三态：running / 僵占（控制器在线但非本面板进程）/ stopped
  if (st.running) {
    dot.className = 'dot on';
    $('state').textContent = '运行中';
    $('meta').textContent = `pid ${st.pid} · owner ${st.owner || '?'}` +
      (st.version ? ` · Mihomo ${st.version}` : '');
  } else if (st.version) {
    dot.className = 'dot odd';
    $('state').textContent = '僵占实例';
    $('meta').textContent = `控制器在线但非本面板启动 · Mihomo ${st.version}`;
  } else {
    dot.className = 'dot off';
    $('state').textContent = '已停止';
    $('meta').textContent = `控制器 ${st.controller} 无响应`;
  }

  power.classList.toggle('on', st.running);
  $('power-t').textContent = st.running ? '停止' : '启动';
  power.disabled = busy;

  // 提示条
  const note = $('note');
  if (st.note) {
    note.textContent = st.note;
    note.classList.remove('hidden');
    note.classList.toggle('err', !st.running && !st.version);
  } else {
    note.classList.add('hidden');
  }

  $('conn').textContent =
    `控制器 ${st.controller} · 混合端口 ${st.mixed_port} · TUN ${st.tun ? '启用' : '未启用'}`;

  // 卡片
  $('cn').textContent = st.connections;
  $('ver').textContent = st.version || '—';

  // 模式
  document.querySelectorAll('#modes button').forEach((b) => {
    b.classList.toggle('on', b.dataset.mode === st.mode);
    b.disabled = !st.version;
  });
}

/* ── 速率曲线 ──────────────────────────────────────────────── */

function pushRate(down, up) {
  chartDown.push(down);
  chartUp.push(up);
  if (chartDown.length > CHART_N) chartDown.shift();
  if (chartUp.length > CHART_N) chartUp.shift();
}

function drawChart(down, up) {
  const cv = $('chart');
  const dpr = window.devicePixelRatio || 1;
  const w = cv.clientWidth;
  const h = cv.clientHeight;
  if (!w || !h) return;

  cv.width = w * dpr;
  cv.height = h * dpr;
  const ctx = cv.getContext('2d');
  ctx.scale(dpr, dpr);
  ctx.clearRect(0, 0, w, h);

  const series = [down, up];
  // 量程取所有采样点的最大值，并保证非零——否则全 0 时除零得到 NaN，
  // 画出来是一条空白曲线，看不出是"没流量"还是"画崩了"。
  const peak = Math.max(1, ...down, ...up);

  // 网格线（3 条）
  ctx.strokeStyle = '#33363c';
  ctx.lineWidth = 1;
  for (let i = 1; i <= 3; i++) {
    const y = Math.round((h / 4) * i) + 0.5;
    ctx.beginPath();
    ctx.moveTo(0, y);
    ctx.lineTo(w, y);
    ctx.stroke();
  }

  series.forEach((data, si) => {
    if (data.length < 2) return;
    const color = si === 0 ? '#4c8dff' : '#3ecf8e';

    // 面积
    const grad = ctx.createLinearGradient(0, 0, 0, h);
    grad.addColorStop(0, color + '40');
    grad.addColorStop(1, color + '00');

    ctx.beginPath();
    ctx.moveTo(0, h);
    data.forEach((v, i) => {
      const x = (i / (CHART_N - 1)) * w;
      const y = h - (v / peak) * (h - 4) - 2;
      ctx.lineTo(x, y);
    });
    ctx.lineTo(w, h);
    ctx.closePath();
    ctx.fillStyle = grad;
    ctx.fill();

    // 线
    ctx.beginPath();
    data.forEach((v, i) => {
      const x = (i / (CHART_N - 1)) * w;
      const y = h - (v / peak) * (h - 4) - 2;
      i === 0 ? ctx.moveTo(x, y) : ctx.lineTo(x, y);
    });
    ctx.strokeStyle = color;
    ctx.lineWidth = 1.6;
    ctx.lineJoin = 'round';
    ctx.stroke();
  });

  // 峰值标注
  ctx.fillStyle = '#6b7078';
  ctx.font = '10px -apple-system, sans-serif';
  ctx.textAlign = 'right';
  ctx.fillText(fmtRate(peak), w - 4, 11);
}

/* ── 轮询 ──────────────────────────────────────────────────── */

/**
 * 累计字节数 → 速率。
 *
 * /api/state 只回累计值，画图必须先差分成速率：直接画累计值只会得到一条
 * 单调上升的曲线，完全看不出当前在跑多少。
 *
 * 首次采样没有"上一帧"，返回 0 而不是拿 0 当基线——否则第一条采样会算出
 * 一个等于累计值的假尖峰。
 */
const rates = { prevDown: null, prevUp: null, prevT: 0 };

function toRates(traffic) {
  const now = Date.now() / 1000;
  const down = Number(traffic?.down) || 0;
  const up = Number(traffic?.up) || 0;

  if (rates.prevT === 0) {
    rates.prevDown = down;
    rates.prevUp = up;
    rates.prevT = now;
    return { down: 0, up: 0 };
  }

  const dt = now - rates.prevT;
  // 采样间隔过短（<0.5s）时差分噪声会放大到失真，跳过这一帧，
  // 保留上一帧的速率继续画。
  if (dt < 0.5) return { down: rates.down ?? 0, up: rates.up ?? 0 };

  // 计数器可能被内核重置，负增量按 0 处理
  const r = {
    down: Math.max(0, down - rates.prevDown) / dt,
    up: Math.max(0, up - rates.prevUp) / dt,
  };
  rates.prevDown = down;
  rates.prevUp = up;
  rates.prevT = now;
  rates.down = r.down;
  rates.up = r.up;
  return r;
}

async function tick() {
  try {
    const st = await api('/api/state');
    render(st);

    const r = toRates(st.traffic);
    pushRate(r.down, r.up);
    $('dn').textContent = fmtRate(r.down);
    $('up').textContent = fmtRate(r.up);
    drawChart(chartDown, chartUp);
  } catch (e) {
    // 后端挂了（用户 Ctrl-C 关掉了）：停掉轮询，别每秒钟刷一个红 toast。
    if (poller) { clearInterval(poller); poller = null; }
    const dot = $('dot');
    dot.className = 'dot off';
    $('state').textContent = '面板已断开';
    $('meta').textContent = e.message;
    powerDisabled();
  }
}

/* ── 启停 ──────────────────────────────────────────────────── */

$('power').addEventListener('click', async () => {
  if (busy) return;
  busy = true;
  $('power').disabled = true;
  $('power-t').textContent = '处理中…';

  try {
    const r = await api('/api/stoggle', { method: 'POST' });
    toast(r.message || '完成', !r.ok);
  } catch (e) {
    toast('操作失败：' + e.message, true);
  } finally {
    busy = false;
    $('power').disabled = false;
    await tick();
  }
});

/* ── 模式 ──────────────────────────────────────────────────── */

document.querySelectorAll('#modes button').forEach((btn) => {
  btn.addEventListener('click', async () => {
    try {
      const r = await api('/api/mode', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ mode: btn.dataset.mode }),
      });
      toast(r.message);
      await tick();
    } catch (e) {
      toast(e.message, true);
    }
  });
});

/* ── 代理组 ────────────────────────────────────────────────── */

let groupsLoaded = false;

async function loadGroups() {
  if (groupsLoaded) return;
  const box = $('groups');
  try {
    const p = await api('/api/proxies');
    const names = Object.keys(p || {});
    $('pnote').textContent = `${names.length} 组`;

    // 只列可切换的组（Selector / URLTest / Fallback / LoadBalance）——
    // Direct / Reject / Compatible 这类是固定出口，列出来点不动。
    const switchable = ['Selector', 'URLTest', 'Fallback', 'LoadBalance'];
    const items = names
      .filter((n) => switchable.includes(p[n].type) && Array.isArray(p[n].all) && p[n].all.length)
      .sort((a, b) => a.localeCompare(b));

    if (!items.length) {
      box.innerHTML = '<p class="empty">没有可切换的代理组</p>';
      groupsLoaded = true;
      return;
    }

    box.innerHTML = '';
    items.forEach((name) => {
      const g = p[name];
      const wrap = document.createElement('div');
      wrap.className = 'grp';

      const head = document.createElement('div');
      head.className = 'grp-h';
      head.innerHTML =
        `<span class="grp-n"></span>` +
        `<span class="grp-c">${g.all.length}</span>` +
        `<span class="grp-cur"></span>`;
      head.querySelector('.grp-n').textContent = name;
      head.querySelector('.grp-cur').textContent = g.now || '—';

      const nodes = document.createElement('div');
      nodes.className = 'nodes';
      g.all.forEach((node) => {
        const b = document.createElement('button');
        b.textContent = node;
        if (node === g.now) b.classList.add('on');
        b.addEventListener('click', async (ev) => {
          ev.stopPropagation();
          try {
            await api('/api/select', {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ group: name, node }),
            });
            nodes.querySelectorAll('button').forEach((x) => x.classList.remove('on'));
            b.classList.add('on');
            head.querySelector('.grp-cur').textContent = node;
            toast(`${name} → ${node}`);
          } catch (e) {
            toast(e.message, true);
          }
        });
        nodes.appendChild(b);
      });

      head.addEventListener('click', () => wrap.classList.toggle('open'));
      wrap.append(head, nodes);
      box.appendChild(wrap);
    });

    // 展开第一组，否则用户看到一堆折叠条会以为坏了
    box.querySelector('.grp')?.classList.add('open');
    groupsLoaded = true;
  } catch (e) {
    box.innerHTML = `<p class="empty">加载失败：${escapeHtml(e.message)}</p>`;
  }
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) =>
    ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

/* ── 启动 ──────────────────────────────────────────────────── */

window.addEventListener('resize', () => drawChart(chartDown, chartUp));

tick();
poller = setInterval(tick, POLL_MS);

// 代理组不需要每秒拉——切一次即可，之后靠局部更新
setTimeout(loadGroups, 600);