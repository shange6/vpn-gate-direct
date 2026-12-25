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

## 依赖

`Cargo.toml` 中 `usque-core`、`usque-openvpn`、`smoltcp`、`ts_netstack_smoltcp` 以 `git + path` 方式指向 `shange6/usque-app` 的 `feat/vpngate-local-probe` 分支，以便独立检出即可构建。离线开发时可在本地 `.cargo/config.toml` 覆盖为本机路径。

## 已知限制

- 仅支持 TCP 协议的 OpenVPN profile；UDP profile 在测通与代理中跳过。
- 目标主机名尚未通过隧道内 DNS 解析，当前仅支持 IP 字面量目标，存在 DNS 泄漏风险。
- 测通只验证隧道内 TCP 可连，未做 HTTPS 204 应用层与证书校验。
- 目录获取失败时没有 WARP 兜底，沿用上一份有效缓存并报告 `Unavailable`。
- 需要在具备 Rust 1.97.1+ 与 CMake 的环境执行 `cargo check` / 构建；本仓库初始提交为静态核验后的源码，尚未完成编译验证。

## 与 usque-app 的关系

| 维度 | usque-app | vpn-gate-direct |
| --- | --- | --- |
| 目录拉取 | 物理直连优先，失败可经 WARP 兜底 | 仅物理直连，无 WARP 依赖 |
| 本机测通 | WARP 链内 HTTPS 204 探测 | 真实直连 OpenVPN 隧道内 TCP 探测 |
| 流量出口 | TUN 虚拟网卡 + 规则/Kill Switch | 用户态 IP 栈 + 本机 HTTP/SOCKS5 监听 |
| 控制面 | Flutter GUI + Desktop Engine | CLI |
