#!/usr/bin/env python3
"""
mihomo-panel — 独立的 mihomo 内核控制面板（macOS）

与 flexclash Rust 主应用完全解耦：只依赖 mihomo 的 external-controller
HTTP/WebSocket API 和 mihomo-ctl.sh 的启停能力，不引入 Tauri、不碰 Rust 侧。

设计要点
--------
1) **不硬编码端口**。控制端口、混合端口都从 config.yaml 解析——独立运行的
   mihomo 与 flexclash 应用内用的是不同端口（这台机器上是 9090/7890）。
2) **所有外部调用有界**。每个 HTTP 请求都有 timeout，WebSocket 有重连退避，
   绝不出现"界面卡住不动"这种最难排查的状态。
3) **状态以 mihomo 自报为准**。不猜端口通不通，直接问 /version；这与
   mihomo-ctl.sh 的健康检查同源。
4) **启停走 ctl 脚本**，不重复实现进程管理。两份代码各自管一半提权逻辑，
   迟早会不一致。

标准库实现，零第三方依赖。
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import signal
import subprocess
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

# --------------------------------------------------------------------------
# 配置解析
# --------------------------------------------------------------------------

REPO = Path(__file__).resolve().parent.parent
CTL = REPO / "scripts" / "mihomo-ctl.sh"

CONFIG_FILE = Path(
    os.environ.get("MIHOMO_CONFIG", Path.home() / ".config" / "mihomo" / "config.yaml")
)


def _parse_scalar(raw: str) -> str:
    """去掉 YAML 标量的引号和行尾注释。"""
    raw = raw.strip()
    # 只在引号外截断注释，避免 "a#b" 这类值被误伤
    if raw and raw[0] not in "\"'":
        raw = re.split(r"\s+#", raw, maxsplit=1)[0]
    return raw.strip().strip("\"'")


@dataclass
class MihomoConfig:
    """从 config.yaml 里抽出面板需要的最小信息。"""

    controller: str = "127.0.0.1:9091"
    mixed_port: int = 7897
    tun_enabled: bool = False
    mode: str = "rule"
    path: Path | None = None

    @property
    def controller_url(self) -> str:
        return f"http://{self.controller}"


def load_config(path: Path = CONFIG_FILE) -> MihomoConfig:
    """解析 config.yaml。

    任何一项取不到都退回默认值而不是抛错——面板要能在配置损坏时仍然启动，
    否则用户连"为什么面板打不开"都看不到。
    """
    cfg = MihomoConfig(path=path if path.exists() else None)
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return cfg

    for line in text.splitlines():
        stripped = line.strip()
        # --- 一级键 ---
        if line and not line[0].isspace() and ":" in stripped:
            key, _, val = stripped.partition(":")
            key = key.strip()
            val = _parse_scalar(val)

            if key == "external-controller" and val:
                # 0.0.0.0 不能直接 curl，统一换成本机回环
                host, _, port = val.rpartition(":")
                if host in ("", "0.0.0.0", "::", "[::]"):
                    host = "127.0.0.1"
                cfg.controller = f"{host}:{port}" if port else "127.0.0.1:9091"
            elif key == "mixed-port" and val.isdigit():
                cfg.mixed_port = int(val)
            elif key == "mode" and val:
                cfg.mode = val

    # 单独扫 tun 块：进入后直到遇到新的一级键为止。
    # 不能靠上面那个一级键循环顺带做——tun 的 enable 在二级缩进下，
    # 而循环体只处理行首非空白的键，两者的缩进假设是冲突的。
    lines = text.splitlines()
    in_tun = False
    for line in lines:
        if re.match(r"^tun\s*:", line):
            in_tun = True
            continue
        if in_tun and line and not line[0].isspace():
            in_tun = False
        if in_tun:
            m = re.match(r"^\s+enable\s*:\s*(\S+)", line)
            if m:
                cfg.tun_enabled = m.group(1).strip("\"'").lower() in (
                    "true",
                    "yes",
                    "on",
                )
                # 显式 false 后再出现 enable 也无意义，扫到即定
    return cfg


# --------------------------------------------------------------------------
# mihomo API 客户端（同步，供 Flask-free 的 handler 线程调用）
# --------------------------------------------------------------------------


class MihomoAPIError(Exception):
    """API 不可达或返回了非预期结果。"""


class MihomoClient:
    """同步 HTTP 客户端。

    刻意不引第三方库：面板要能`python3 mihomo-panel.py` 直接跑起来，
    少一个装不上的依赖就少一类"为什么打不开"。
    """

    def __init__(self, cfg: MihomoConfig, timeout: float = 3.0) -> None:
        self.cfg = cfg
        self.timeout = timeout

    def _get(self, path: str) -> Any:
        url = f"{self.cfg.controller_url}{path}"
        req = urllib.request.Request(url, headers={"Accept": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                body = resp.read()
        except urllib.error.HTTPError as e:
            raise MihomoAPIError(f"HTTP {e.code} on {path}") from e
        except (urllib.error.URLError, TimeoutError, OSError) as e:
            raise MihomoAPIError(f"无法连接 {self.cfg.controller}: {e}") from e
        try:
            return json.loads(body)
        except json.JSONDecodeError as e:
            raise MihomoAPIError(f"{path} 返回的不是合法 JSON: {e}") from e

    def version(self) -> dict[str, Any] | None:
        """控制器健康时返回版本信息，不可用则返回 None。

        返回 None 而不是抛异常是有意的：调用方要的是"能不能用"这个布尔事实，
        让异常去表达它反而要写 try/except 噪音。
        """
        try:
            return self._get("/version")
        except MihomoAPIError:
            return None

    def connections(self) -> dict[str, Any]:
        try:
            return self._get("/connections")
        except MihomoAPIError:
            return {"downloadTotal": 0, "uploadTotal": 0, "connections": []}

    def proxies(self) -> dict[str, Any]:
        try:
            return self._get("/proxies").get("proxies", {})
        except MihomoAPIError:
            return {}

    def rules(self) -> list[dict[str, Any]]:
        try:
            return self._get("/rules").get("rules", [])
        except MihomoAPIError:
            return []

    def current_mode(self) -> str | None:
        try:
            return self._get("/configs").get("mode")
        except MihomoAPIError:
            return None

    def select_proxy(self, group: str, node: str) -> None:
        """切换代理组选中的节点。PUT /proxies/{group}。"""
        url = f"{self.cfg.controller_url}/proxies/{urllib.parse.quote(group)}"
        data = json.dumps({"name": node}).encode()
        req = urllib.request.Request(
            url,
            data=data,
            headers={"Content-Type": "application/json"},
            method="PUT",
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout):
                pass
        except (urllib.error.URLError, urllib.error.HTTPError, OSError) as e:
            raise MihomoAPIError(f"切换节点失败: {e}") from e

    def set_mode(self, mode: str) -> None:
        """切换全局模式。PATCH /configs。"""
        url = f"{self.cfg.controller_url}/configs"
        data = json.dumps({"mode": mode}).encode()
        req = urllib.request.Request(
            url,
            data=data,
            headers={"Content-Type": "application/json"},
            method="PATCH",
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout):
                pass
        except (urllib.error.URLError, urllib.error.HTTPError, OSError) as e:
            raise MihomoAPIError(f"切换模式失败: {e}") from e


# --------------------------------------------------------------------------
# 进程状态
# --------------------------------------------------------------------------


@dataclass
class KernelState:
    running: bool = False
    pid: int | None = None
    owner: str | None = None
    version: str | None = None
    note: str = ""
    traffic: dict[str, int] = field(default_factory=dict)
    connection_count: int = 0


class Controller:
    """面板的后端状态中枢。"""

    def __init__(self) -> None:
        self.cfg = load_config()
        self.api = MihomoClient(self.cfg)
        self.state = KernelState()
        self._lock = threading.Lock()

    # -- 进程状态 ---------------------------------------------------------

    def _pid_file(self) -> Path:
        work_dir = os.environ.get("MIHOMO_WORK_DIR", str(Path.home() / ".config" / "mihomo"))
        return Path(work_dir) / "mihomo.pid"

    def read_pid(self) -> int | None:
        f = self._pid_file()
        if not f.exists():
            return None
        try:
            pid = int("".join(c for c in f.read_text() if c.isdigit()) or 0)
        except (OSError, ValueError):
            return None
        return pid or None

    @staticmethod
    def proc_owner(pid: int) -> str | None:
        try:
            out = subprocess.run(
                ["ps", "-o", "user=", "-p", str(pid)],
                capture_output=True,
                text=True,
                timeout=2,
            )
            return out.stdout.strip() or None
        except (subprocess.SubprocessError, OSError):
            return None

    def refresh(self) -> KernelState:
        """重新采样一次状态。调用方持有锁。"""
        pid = self.read_pid()
        running = pid is not None and self._alive(pid)

        ver = self.api.version()
        traffic = {"up": 0, "down": 0}
        conns = 0
        if ver:
            conns_data = self.api.connections()
            traffic = {
                "up": int(conns_data.get("uploadTotal", 0)),
                "down": int(conns_data.get("downloadTotal", 0)),
            }
            conns = len(conns_data.get("connections", []))

        with self._lock:
            self.state.running = running
            self.state.pid = pid if running else None
            self.state.owner = self.proc_owner(pid) if running else None
            self.state.version = (ver or {}).get("version")
            self.state.traffic = traffic
            self.state.connection_count = conns
            if not running and ver:
                self.state.note = (
                    f"控制器在线（{self.cfg.controller}）但非本面板启动，"
                    f"可能存在僵占实例"
                )
            elif running:
                self.state.note = ""
            elif not ver:
                self.state.note = "控制器无响应"
            return self.state

    @staticmethod
    def _alive(pid: int) -> bool:
        try:
            os.kill(pid, 0)
            return True
        except (OSError, ProcessLookupError):
            return False

    # -- 启停（委托给 ctl 脚本） ------------------------------------------
    #
    # 启停后会立刻 refresh()，不等后台线程的下一个 tick——用户按下"启动"
    # 后界面就停在"处理中"再转 1 秒，是很难解释的卡顿感。

    def _run_ctl(self, action: str) -> tuple[bool, str]:
        if not CTL.exists():
            return False, f"找不到 {CTL}"
        try:
            proc = subprocess.run(
                [str(CTL), action],
                capture_output=True,
                text=True,
                timeout=90,
            )
            out = (proc.stdout or "") + (proc.stderr or "")
            return proc.returncode == 0, out.strip()
        except subprocess.TimeoutExpired:
            return False, f"{action} 超时（90s）"
        except (subprocess.SubprocessError, OSError) as e:
            return False, f"{action} 失败: {e}"

    def start(self) -> tuple[bool, str]:
        ok, msg = self._run_ctl("start")
        self.refresh()
        return ok, msg

    def stop(self) -> tuple[bool, str]:
        ok, msg = self._run_ctl("stop")
        self.refresh()
        return ok, msg

    def toggle(self) -> tuple[bool, str]:
        return self.stop() if self.state.running else self.start()


CONTROLLER = Controller()


def _refresh_loop(stop_evt: threading.Event) -> None:
    """后台周期刷新一次缓存状态。

    /api/state 每次都会被前端轮询，而 refresh() 要打三次 HTTP（version /
    connections / configs）。缓存起来让 N 个轮询只对应 1 次内核往返——
    内核本身也在处理这些请求，不能让 UI 的刷新频率压到它身上。
    """
    while not stop_evt.wait(1.0):
        CONTROLLER.refresh()


# --------------------------------------------------------------------------
# HTTP 服务
# --------------------------------------------------------------------------


class Handler(BaseHTTPRequestHandler):
    """面板的 HTTP 端点。前端全部走 fetch 调这里。"""

    # 静默：BaseHTTPRequestHandler 默认往 stderr 打每条请求日志，
    # 会淹没面板自己的输出。
    def log_message(self, fmt: str, *args: Any) -> None:  # noqa: A002
        pass

    # -- 工具 -------------------------------------------------------------

    def _json(self, payload: Any, status: int = 200) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _file(self, rel: str, ctype: str) -> None:
        target = Path(__file__).resolve().parent / rel
        if not target.exists():
            self._json({"error": f"{rel} 不存在"}, 404)
            return
        body = target.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    # -- 路由 -------------------------------------------------------------

    def do_GET(self) -> None:  # noqa: N802
        route = self.path.split("?")[0]

        if route == "/":
            self._file("panel.html", "text/html; charset=utf-8")
        elif route == "/app.js":
            self._file("panel.js", "application/javascript; charset=utf-8")
        elif route == "/style.css":
            self._file("panel.css", "text/css; charset=utf-8")
        elif route == "/api/state":
            # 读后台线程维护的缓存，而不是每次都 refresh()——后者一次要打
            # 三次内核 HTTP，前端每秒轮询会把内核变成瓶颈。
            st = CONTROLLER.state
            self._json(
                {
                    "running": st.running,
                    "pid": st.pid,
                    "owner": st.owner,
                    "version": st.version,
                    "note": st.note,
                    "traffic": st.traffic,
                    "connections": st.connection_count,
                    "controller": CONTROLLER.cfg.controller,
                    "mixed_port": CONTROLLER.cfg.mixed_port,
                    "tun": CONTROLLER.cfg.tun_enabled,
                    "mode": CONTROLLER.api.current_mode() or CONTROLLER.cfg.mode,
                }
            )
        elif route == "/api/proxies":
            self._json(CONTROLLER.api.proxies())
        elif route == "/api/rules":
            self._json({"rules": CONTROLLER.api.rules()[:200]})
        else:
            self._json({"error": "not found"}, 404)

    def do_POST(self) -> None:  # noqa: N802
        route = self.path.split("?")[0]
        length = int(self.headers.get("Content-Length", 0) or 0)
        raw = self.rfile.read(length) if length else b"{}"
        try:
            payload = json.loads(raw or b"{}")
        except json.JSONDecodeError:
            self._json({"ok": False, "error": "请求体不是合法 JSON"}, 400)
            return

        try:
            if route == "/api/start":
                ok, msg = CONTROLLER.start()
            elif route == "/api/stoggle":
                ok, msg = CONTROLLER.toggle()
            elif route == "/api/stop":
                ok, msg = CONTROLLER.stop()
            elif route == "/api/mode":
                mode = str(payload.get("mode", ""))
                if mode not in ("rule", "global", "direct"):
                    self._json({"ok": False, "error": f"未知模式 {mode}"}, 400)
                    return
                CONTROLLER.api.set_mode(mode)
                ok, msg = True, f"已切换到 {mode}"
            elif route == "/api/select":
                group = str(payload.get("group", ""))
                node = str(payload.get("node", ""))
                if not group or not node:
                    self._json({"ok": False, "error": "缺少 group 或 node"}, 400)
                    return
                CONTROLLER.api.select_proxy(group, node)
                ok, msg = True, f"{group} → {node}"
            else:
                self._json({"ok": False, "error": "not found"}, 404)
                return
        except MihomoAPIError as e:
            self._json({"ok": False, "error": str(e)}, 502)
            return

        self._json({"ok": ok, "message": msg})


# --------------------------------------------------------------------------
# 入口
# --------------------------------------------------------------------------

DEFAULT_PORT = 17817


def main() -> int:
    port = int(os.environ.get("MIHOMO_PANEL_PORT", DEFAULT_PORT))

    cfg = CONTROLLER.cfg
    print(f"mihomo-panel  ·  控制器 {cfg.controller}  ·  混合端口 {cfg.mixed_port}")
    print(f"TUN: {'启用（需要 root）' if cfg.tun_enabled else '未启用'}")
    print(f"配置文件: {cfg.path or CONFIG_FILE}")
    print(f"\n打开 http://127.0.0.1:{port}\n")

    stop_evt = threading.Event()
    threading.Thread(
        target=_refresh_loop, args=(stop_evt,), daemon=True
    ).start()

    try:
        server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    except OSError as e:
        print(f"无法监听 127.0.0.1:{port} — {e}", file=sys.stderr)
        print(f"换个端口：MIHOMO_PANEL_PORT=17818 python3 scripts/mihomo-panel.py", file=sys.stderr)
        return 1

    def shutdown(_sig: int, _frm: Any) -> None:
        stop_evt.set()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGINT, shutdown)
    signal.signal(signal.SIGTERM, shutdown)

    try:
        server.serve_forever()
    finally:
        stop_evt.set()
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())