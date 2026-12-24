# oneTable

**纯 Rust + Windows 原生 API 打造的极简低延迟 P2P 联机工具。**
单文件约 4.7 MB，零 Electron / FFmpeg / Qt / SDL2 依赖，开箱即用。

---

## 核心能力

- **智能 P2P 传输内核**
  - 自动选路：`局域网直连 > 公网 IPv6 > IPv4 P2P 打洞 > 好友中继`，支持多路径聚合与实时测速。
  - 抢占式优先级队列：`键鼠控制 / 游戏包 (Realtime)` 绝对优先，可直接腰斩视频流突发；内核 `fast_sink` 绕开界面线程，缩托盘后台照样满速零抖动。
- **通用虚拟局域网（WinTun）**
  - 一键加入 `10.88.0.x/24` 虚拟局域网，自动配置 MTU 1240、TCP MSS 钳制、通用广播/组播发现路由与独立接口防火墙放行；支持各类局域网联机游戏（MC、War3、CS、红警 IPXWrapper 等）。
  - 退出即自动卸载虚拟网卡、路由与防火墙规则，不污染宿主机网络。
- **硬件零拷贝远程桌面 & 协作画板**
  - `DXGI` 抓屏 → `D3D11 VideoProcessor`（BT.709 Full-Range 0–255 原色）→ `Media Foundation` 硬编硬解（H.264 / H.265）→ 独立 Win32+DX11 SwapChain 渲染，全程显存直通。
  - 局域网 0 FEC 直通、公网自动开启 Reed-Solomon FEC + AIMD 动态码率；键鼠输入在 UDP 收包线程 `<0.1ms` 直注。
  - 支持多人同时观看、单人独占控制权（手动同意 / 自动允许 / 随时收回）、渐变激光协作画笔（宿主机自动从抓屏管线剔除，零重影）。
- **开箱即用的房间与桌面体验**
  - 支持 **信令联机（大厅 / 房间链接一键加入）** 与 **无信令 P2P 直连** 双模式。
  - 内置广播文字聊天室（可调字号、单条删除、清屏、免打扰）、系统托盘后台常驻、后台原生弹窗通知、单开保护（设置中可切换多开）及 GitHub Releases 自动更新。

---

## 下载与使用

直接前往 [Releases](https://github.com/1182793425/oneTable/releases/latest) 下载 `onetable.exe` 双击运行。

> 开启「虚拟局域网」时需右键以**管理员身份**运行（首次使用自动下载 `wintun.dll`）。

---

## 本地构建

环境要求：Windows 10/11 + Rust stable（MSVC 工具链）。

```powershell
# 运行测试
cargo test

# 编译 Release 单文件
cargo build --release
```

产物位于 `target\release\onetable.exe`。

---

## 架构速览

```text
src/
├── kernel/   # tokio UDP 传输内核：STUN/打洞、EWMA 选路、多路径聚合、抢占式队列
├── remote/   # DXGI 抓屏、MFT 硬编/硬解、RS-FEC 分片重组、DX11 观看端、激光画板
├── vlan.rs   # WinTun L3 虚拟网卡壳：通用广播/组播发现、MSS 钳制、防火墙自动托管
├── signal.rs # 信令客户端（WebSocket + 大厅 + 房间链接）
├── direct.rs # 无信令 P2P 邀请链接直连
├── tray.rs   # Win32 原生系统托盘
├── notify.rs # Windows 后台通知抽象层
├── updater.rs# GitHub Releases 自动检查与热更新
└── app.rs    # egui 极简主界面
```

---

## 参考与致谢

- [Sunshine](https://github.com/LizardByte/Sunshine) — 参考了 DXGI 桌面抓屏生命周期、显存零拷贝色彩管线及低延迟硬编码思路
- [moonlight-common-c](https://github.com/moonlight-stream/moonlight-common-c) — 参考了视频分片乱序重组、FEC 抗丢包恢复及 IDR 关键帧节流机制
- [WinTun](https://www.wintun.net/) — WireGuard 官方签名 Windows Layer 3 虚拟网卡驱动（运行时动态加载）
- 核心 Rust 生态：[tokio](https://github.com/tokio-rs/tokio) · [egui / eframe](https://github.com/emilk/egui) · [windows-rs](https://github.com/microsoft/windows-rs) · [reed-solomon-simd](https://github.com/AndersTrier/reed-solomon-simd)

---

## 开源协议

本项目采用 [MIT License](LICENSE) 开源。运行时按需加载的 `wintun.dll` 遵循其原项目（WireGuard / WinTun）的独立许可协议。
