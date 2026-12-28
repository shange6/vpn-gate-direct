# vpn-gate-direct

独立的 VPN Gate 直连客户端原型：不经过 WARP / MASQUE 底层，直接拉取 VPN Gate 目录、做真实隧道本机测通，并在精选节点上提供 HTTP CONNECT 与 SOCKS5 代理。

代码从 [shange6/usque-app](https://github.com/shange6/usque-app) 派生，复用 `usque-core` 的目录校验与测通调度子集，以及 `usque-openvpn` 会话与 `ts_netstack_smoltcp` 用户态 IP 栈。

## 当前阶段

- **阶段一**：直连获取 VPN Gate 目录（镜像竞速、SHA-256 校验、原子缓存切换），复用 `usque-core::vpngate` 的列表/筛选/持久化。
- **阶段二**：物理 TCP 直连 OpenVPN、2 字节长度前缀帧拆封、用户态 IP 栈桥接；`probe` 用真实隧道内 TCP 连 `1.1.1.1:443` 验证；`serve` 暴露 HTTP CONNECT 与 SOCKS5 代理。

## 命令

```bash
cargo run -- refresh                              # 拉取并校验目录
cargo run -- list [--country CC] [--limit N] [--verified]
cargo run -- probe [--target 10..100] [--country CC]   # 真实隧道本机测通
cargo run -- select <server_id>                   # 导出选中节点 .ovpn
cargo run -- serve <server_id> [--http 127.0.0.1:10809] [--socks5 127.0.0.1:10808]
```

缓存目录：`VPN_GATE_DIRECT_CACHE` 环境变量，默认 Windows 为 `%LOCALAPPDATA%\vpn-gate-direct`，其他系统为 `$XDG_DATA_HOME/vpn-gate-direct`（未设置时为当前目录）。

### 网络路径（信息获取与隧道分离）

- **信息获取**（目录 `refresh` 与单节点 `.ovpn` `profile`）：默认直连；设置 `VPN_GATE_DIRECT_HTTP_PROXY=http://host:port`（或兼容别名 `VPN_GATE_DIRECT_PROXY`）后，经该 HTTP CONNECT 代理下载目录与配置，仍复用上游的 URL 白名单、体积上限、SHA-256 校验与超时预算。
- **OpenVPN 物理隧道**：始终直连节点，不使用上面的信息代理。仅当显式设置 `VPN_GATE_DIRECT_TUNNEL_PROXY=http://host:port` 时，物理 TCP 才经 CONNECT 代理。
- `VPN_GATE_DIRECT_DEBUG=1` 打印 OpenVPN 状态与帧级调试事件。

```bash
VPN_GATE_DIRECT_HTTP_PROXY=http://127.0.0.1:20808 vpn-gate-direct refresh
VPN_GATE_DIRECT_HTTP_PROXY=http://127.0.0.1:20808 vpn-gate-direct serve <server_id>
```

## 依赖与构建

`Cargo.toml` 中 `usque-core`、`usque-openvpn` 以 git 依赖指向 `shange6/usque-app` 的 `feat/vpngate-local-probe` 分支；Cargo 会从该仓库的 workspace 中解析同名包（不允许 `git` 与 `path` 同时指定）。`smoltcp` 与 `ts_netstack_smoltcp` 直接使用 crates.io 版本（分别为 0.14.0 与 0.7.1），`Cargo.lock` 已提交以固定依赖。离线开发时可在本地 `.cargo/config.toml` 用 `[patch]` 覆盖为本机路径。

构建需要：Rust 1.97.1+、C/C++ 编译器（Windows 上为 MSVC 或 MinGW-w64 UCRT）、CMake 与 Ninja。`usque-openvpn` 的 build script 会用 CMake 编译 OpenVPN3/mbedTLS 静态库，因此 `cmake`/`g++`/`ninja` 需在 PATH 中，Windows GNU host 建议设 `CMAKE_GENERATOR=Ninja`。仓库的 `build.rs` 只在 `windows-gnu` 目标追加 `-lstdc++`，补上上游 build script 在 MinGW 下缺失的 C++ 运行时链接（MSVC 不受影响）。

验证状态（Windows `x86_64-pc-windows-gnu`，Rust 1.97.1 / GCC 16.2.0 / CMake 4.5.1 / Ninja 1.13.2）：`cargo check` 与 `cargo build --release` 均零警告通过；`refresh` 成功拉取并校验约 4951 个节点（直连时走镜像兜底，经信息代理时主源直接命中），`list` 与 `select <server_id>`（按需下载并校验 `.ovpn`）均通过。`probe` 已实现逐节点 `RESULT`/`PROGRESS` 输出，但真实隧道握手与 HTTP/SOCKS5 代理转发尚未在允许 TCP 出站的网络上联调通过。

## 已知限制

- 仅支持 TCP 协议的 OpenVPN profile；UDP profile 在测通与代理中跳过。
- 目标主机名尚未通过隧道内 DNS 解析，当前仅支持 IP 字面量目标，存在 DNS 泄漏风险。
- 测通只验证隧道内 TCP 可连，未做 HTTPS 204 应用层与证书校验。
- 目录获取失败时没有 WARP 兜底，沿用上一份有效缓存并报告 `Unavailable`。
- 真实隧道握手与 HTTP/SOCKS5 代理转发尚未在允许 TCP 出站的网络上验证；在受限网络（直连节点端口超时、或 CONNECT 代理在首帧后断开）下会失败。

## 与 usque-app 的关系

| 维度 | usque-app | vpn-gate-direct |
| --- | --- | --- |
| 目录拉取 | 物理直连优先，失败可经 WARP 兜底 | 物理直连（可选 HTTP 代理获取信息），无 WARP 依赖 |
| 本机测通 | WARP 链内 HTTPS 204 探测 | 真实直连 OpenVPN 隧道内 TCP 探测 |
| 流量出口 | TUN 虚拟网卡 + 规则/Kill Switch | 用户态 IP 栈 + 本机 HTTP/SOCKS5 监听 |
| 控制面 | Flutter GUI + Desktop Engine | CLI |
