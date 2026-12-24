# oneTable

纯 Rust + Windows 原生 API 的低延迟 P2P 联机工具。单文件 ~4.7 MB，无重型运行时。

## 能做什么

- **P2P 组网内核**：`局域网 > IPv6 > IPv4 打洞 > 好友中继` 自动选路与多路径聚合；键鼠与游戏包绝对优先于视频流。
- **虚拟局域网**：WinTun 一键组网 `10.88.0.x/24`，通用游戏局域网联机，缩托盘满速不掉线，退出即清空网卡与防火墙规则。
- **零拷贝远程桌面**：DXGI + MFT 硬编硬解（H.264/H.265，BT.709 Full-Range 原色）+ 独立 DX11 渲染；支持多人观看、独占控制权审批、共享渐变激光画笔（宿主机自动防重影）。
- **实时语音通话**：WASAPI 低延迟采集播放 + RNNoise 神经网络降噪 + NLMS 回声消除，支持独立调节麦克风/总音量与每个成员单独音量，缩托盘满速不掉线。
- **双模式联机**：信令大厅/房间链接一键加入，或无服务器 P2P 直连；内置聊天室、系统托盘与 GitHub Releases 自动更新。

## 怎么用

1. 从 [Releases](https://github.com/1182793425/oneTable/releases/latest) 下载 `onetable.exe` 直接运行（启用虚拟局域网需管理员身份）。
2. 输入昵称 → 建房或粘贴房间链接加入。
3. 成员右键可测速、查看远程桌面；顶部按钮一键开关虚拟局域网与桌面共享。

配套信令服务器（支持自建）：[signalbox](https://github.com/1182793425/signalbox)

## 构建

```powershell
cargo test
cargo build --release
```

## 参考

- [Sunshine](https://github.com/LizardByte/Sunshine) — DXGI 抓屏、显存零拷贝色彩管线与低延迟硬编码思路
- [moonlight-common-c](https://github.com/moonlight-stream/moonlight-common-c) — 分片重组、FEC 抗丢包与 IDR 恢复思路
- [WinTun](https://www.wintun.net/) · [nnnoiseless (RNNoise)](https://github.com/jneem/nnnoiseless) · [cpal](https://github.com/RustAudio/cpal) · [tokio](https://github.com/tokio-rs/tokio) · [egui](https://github.com/emilk/egui) · [windows-rs](https://github.com/microsoft/windows-rs) · [reed-solomon-simd](https://github.com/AndersTrier/reed-solomon-simd)

## 协议

[MIT License](LICENSE)（运行时按需下载的 `wintun.dll` 遵循其原项目协议）。
