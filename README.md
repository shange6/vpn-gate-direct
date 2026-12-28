# vpn-gate-direct

独立的 VPN Gate 直连客户端：不经过 WARP / MASQUE 底层，直接拉取 VPN Gate 目录、做真实隧道本机测通，并在精选节点上提供 HTTP CONNECT 与 SOCKS5 代理。同时提供 **CLI 与 GUI 两个入口**，共用同一套核心库（`src/lib.rs`）。

代码从 [shange6/usque-app](https://github.com/shange6/usque-app) 派生，复用 `usque-core` 的目录校验与测通调度子集，以及 `usque-openvpn` 会话与 `ts_netstack_smoltcp` 用户态 IP 栈。

## 当前阶段

- **阶段一**：直连获取 VPN Gate 目录（镜像竞速、SHA-256 校验、原子缓存切换），复用 `usque-core::vpngate` 的列表/筛选/持久化。
- **阶段二**：物理 TCP 直连 OpenVPN、2 字节长度前缀帧拆封、用户态 IP 栈桥接；`probe` 用真实隧道内 TCP 连 `1.1.1.1:443` 验证；`serve` 暴露 HTTP CONNECT 与 SOCKS5 代理。
- **阶段三**：egui/eframe GUI（`vpn-gate-direct-gui`），复用同一核心库，支持目录刷新、国家/已测通/关键词筛选、10–100 步长 10 的本机测通与实时进度、选中节点一键连接/断开代理、信息代理与隧道代理设置、日志查看。

## 运行

两个可执行文件安装到同一目录（Windows 默认 `%LOCALAPPDATA%\Programs\vpn-gate-direct`），可任选其一或同时使用：

```bash
vpn-gate-direct-gui.exe                           # 启动图形界面
vpn-gate-direct.exe refresh                       # 拉取并校验目录
vpn-gate-direct.exe list [--country CC] [--limit N] [--verified]
vpn-gate-direct.exe probe [--target 10..100] [--country CC]   # 真实隧道本机测通
vpn-gate-direct.exe select <server_id>            # 导出选中节点 .ovpn
vpn-gate-direct.exe serve <server_id> [--http 127.0.0.1:10809] [--socks5 127.0.0.1:10808]
```

或用 `cargo run --bin vpn-gate-direct -- <command>` / `cargo run --bin vpn-gate-direct-gui`。GUI 直接运行即可，默认信息代理为 `http://127.0.0.1:20808`、隧道代理留空（直连），可在左侧「网络设置」中修改。

缓存目录：`VPN_GATE_DIRECT_CACHE` 环境变量，默认 Windows 为 `%LOCALAPPDATA%\vpn-gate-direct`，其他系统为 `$XDG_DATA_HOME/vpn-gate-direct`（未设置时为当前目录）。

### 网络路径（信息获取与隧道分离）

- **信息获取**（目录 `refresh` 与单节点 `.ovpn` `profile`）：默认直连；设置 `VPN_GATE_DIRECT_HTTP_PROXY=http://host:port`（或兼容别名 `VPN_GATE_DIRECT_PROXY`）后，经该 HTTP CONNECT 代理下载目录与配置，仍复用上游的 URL 白名单、体积上限、SHA-256 校验与超时预算。
- **OpenVPN 物理隧道**：始终直连节点，不使用上面的信息代理。仅当显式设置 `VPN_GATE_DIRECT_TUNNEL_PROXY=http://host:port` 时，物理 TCP 才经 CONNECT 代理。
- `VPN_GATE_DIRECT_DEBUG=1` 打印 OpenVPN 状态与帧级调试事件。

```bash
VPN_GATE_DIRECT_HTTP_PROXY=http://127.0.0.1:20808 vpn-gate-direct refresh
```
GUI 中对应「信息代理」与「隧道代理」两个输入框；若节点 `.ovpn` 已缓存，`serve` 无需设置任何代理环境变量，隧道始终直连。

## 依赖与构建

`Cargo.toml` 中 `usque-core`、`usque-openvpn` 以 git 依赖指向 `shange6/usque-app` 的 `feat/vpngate-local-probe` 分支；Cargo 会从该仓库的 workspace 中解析同名包（不允许 `git` 与 `path` 同时指定）。`smoltcp` 与 `ts_netstack_smoltcp` 直接使用 crates.io 版本（分别为 0.14.0 与 0.7.1），`Cargo.lock` 已提交以固定依赖。离线开发时可在本地 `.cargo/config.toml` 用 `[patch]` 覆盖为本机路径。

构建需要：Rust 1.97.1+、C/C++ 编译器（Windows 上为 MSVC 或 MinGW-w64 UCRT）、CMake 与 Ninja。`usque-openvpn` 的 build script 会用 CMake 编译 OpenVPN3/mbedTLS 静态库，因此 `cmake`/`g++`/`ninja` 需在 PATH 中，Windows GNU host 建议设 `CMAKE_GENERATOR=Ninja`。仓库的 `build.rs` 只在 `windows-gnu` 目标追加 `-lstdc++`，补上上游 build script 在 MinGW 下缺失的 C++ 运行时链接（MSVC 不受影响）。GUI 使用 `eframe 0.38.1` 的轻量 `glow`（OpenGL）后端，不启用重量级 wgpu，Windows 无需额外系统库。

验证状态（Windows `x86_64-pc-windows-gnu`，Rust 1.97.1 / GCC 16.2.0 / CMake 4.5.1 / Ninja 1.13.2）：`cargo check --all-targets` 零警告通过，`cargo build --release` 产出 `vpn-gate-direct.exe`（CLI）与 `vpn-gate-direct-gui.exe`（GUI）；GUI 窗口可正常启动。`refresh` 成功拉取并校验约 4951 个节点（直连时走镜像兜底，经信息代理时主源直接命中），`list` 与 `select` 通过；真实网络下 `probe --target 10` 实测 62 个节点、10 个通过（隧道内 TCP 连 `1.1.1.1:443`，2144–3252 ms），52 个握手超时、1 个 UDP 跳过。HTTP/SOCKS5 代理转发尚待用通过节点实测。

## 已知限制

- 仅支持 TCP 协议的 OpenVPN profile；UDP profile 在测通与代理中跳过。
- 目标主机名尚未通过隧道内 DNS 解析，当前仅支持 IP 字面量目标，存在 DNS 泄漏风险。
- 测通只验证隧道内 TCP 可连，未做 HTTPS 204 应用层与证书校验。
- 目录获取失败时没有 WARP 兜底，沿用上一份有效缓存并报告 `Unavailable`。
- 真实隧道握手已验证可用；HTTP/SOCKS5 代理转发尚未用通过节点实测。在受限网络（直连节点端口超时、或 CONNECT 代理在首帧后断开）下握手会失败。

## 与 usque-app 的关系

| 维度 | usque-app | vpn-gate-direct |
| --- | --- | --- |
| 目录拉取 | 物理直连优先，失败可经 WARP 兜底 | 物理直连（可选 HTTP 代理获取信息），无 WARP 依赖 |
| 本机测通 | WARP 链内 HTTPS 204 探测 | 真实直连 OpenVPN 隧道内 TCP 探测 |
| 流量出口 | TUN 虚拟网卡 + 规则/Kill Switch | 用户态 IP 栈 + 本机 HTTP/SOCKS5 监听 |
| 控制面 | Flutter GUI + Desktop Engine | egui GUI + CLI（共用核心库） |
