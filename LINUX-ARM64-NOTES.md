# HyperClix 1.1.0 — Linux aarch64 适配与修复说明

本仓库基于 HyperClix 1.1.0 上游源码，面向 **Linux aarch64（glibc 2.31，如银河麒麟 V10 SP1 / UKUI Wayland）** 宿主机运行官方 arm64 发行版二进制的场景，记录并合入了实际部署中定位、修复的一批功能与性能问题。

## 运行环境与架构

- 官方发行版二进制依赖 `GLIBC_2.32~2.39` 及 WebKitGTK 4.1 / FFmpeg 6 / PipeWire 1.0.5 等较新运行库，无法直接在 glibc 2.31 宿主运行。
- 采用 **Ubuntu 24.04 aarch64 sysroot（bwrap 用户命名空间隔离）** 提供运行时依赖，宿主 cargo 独立编译 core/daemon/ui 后替换进 sysroot。
- sysroot 经裁剪清理构建期残留，仅保留运行库与最小重编工具链；构建需注入 `BINDGEN_EXTRA_CLANG_ARGS="-I/usr/lib/llvm-18/lib/clang/18/include -I/usr/include/aarch64-linux-gnu"`。

## 关键修复与优化（按主题）

### 身份与互连
- **按对端动态身份**：主身份 `LINUX_PC(14)` 用于 Windows 电脑管家与 P2P 判定，手机/平板会话伴随 `OTHER_PC(21)`（同 UID、同 `cert2` 公钥）。在 `Session::start_link_mode` 与 `dial_lan` 首包 Physical SyncRequest 前按对端选定身份，保证 short_id 与后续 Auth/Networking 一致。解决平板投屏 `ServiceResponse status=3` 与 Windows 发文件被过滤两类互斥身份问题。
- 修复 `Account::validate()` 的证书公钥校验比较，同步 `SessionInner` 账号为可动态切换的存储。

### 投屏方向
- `useViewerAspect.ts`：所有窗口统一 `fitViewerAspect` 跟随实际视频宽高比，不再反向 `resizeAppScreen` 改对端虚拟显示，消除平板横持点应用后反复横屏与黑边拉锯。
- `viewerGeometry.ts`：修正 `computeAppResizeDims` 在横屏原生 + 竖屏窗口下算出正方形尺寸的问题。
- `open_app_viewer`：不再回放旧 `app_window_sizes`，改由对端按自身方向创建，消除「先竖后横」跳变。

### 投屏流畅度与跟手
- `session/actor/sdk.rs`：`MediaCommand::Send` 成功后立即 `flush_now()`，输入事件无需等待下一个 10ms KCP tick（跟手延迟最多降 10ms）。
- `hyperclix-ui/src/video_server.rs`：取帧轮询 8ms → 4ms。
- `ui/src/views/viewer/useViewerInput.ts`：鼠标移动节流 8ms → 4ms（125Hz → 250Hz）。
- `hyperclix-media/src/lib.rs`：`BridgeControl::request_keyframe` 下沉 600ms IDR 冷却，覆盖所有调用点，杜绝弱网乱序下的关键帧风暴。
- `hyperclix-media/src/wfd/mod.rs`：IDR 的 `sent` map 上限清理 + RTSP 关键帧发送 5s 超时（防对端接收窗口 0 阻塞 RTP 接收）+ RTCP RR 2s 节流。
- `hyperclix-media/src/audio.rs`：ALSA `writei` 错误分支加退避与连续失败上限，避免 CPU 打满。
- `transport/discovery.rs`：mDNS 监听线程 `set_read_timeout(500ms)`，防止 `shutdown()` 的 `join()` 挂起并阻塞 Tokio worker。
- `session/actor/data.rs`：每帧 `info!` 降级为 `debug!`（原占日志 10.8%，且每帧构造候选 Vec）。

### 设备发现与重连
- `dbus/connect.rs`：启动自连首轮延迟 3s → 0.5s，已有保存 `ip+port` 的设备跳过 3s mDNS 浏览直接拨号，重连提前约 3~6s。
- `lan_services.rs`：mDNS 重公告周期 25s → 12s，加快附近设备列表刷新。

### 文件传输速度与准确性
- `features/mishare/express.rs`：MiExpress 8 条 TCP lane 由串行建连改为 `try_join_all` 并发（首字节延迟 8×RTT → 1×RTT）。
- `proto/messages/express.rs` + `express.rs::send_bytes`：单次 `bytes` 帧受 `application_data` ~65KiB 上限约束，新增 `bytes_fragment` >60KiB 分片（同 serial，接收端支持 16MiB 重组），修复 300+ 文件批量发送失败；附单元测试。
- `features/mishare/mod.rs`：`file_info` 哈希缓冲 1MiB → 4MiB；`prepare_outgoing` 改为 4 路有界并发 SHA-256 并按原顺序重组。
- `features/mishare/receive.rs`：接收 chunk channel 8 → 16 槽，平滑磁盘抖动对 8 条 lane 的反压。

### 剪贴板与相机同步
- `hyperclixd/src/clipboard/mod.rs`：本地剪贴板向多 peer 发布由串行改为 `join_all` 并行。
- `features/camera/rpc.rs`：action=4 元数据查询重发周期 1500ms → 600ms，加快首帧启动。

## 刻意未改的高风险项

720p60 能力位、KCP 窗口/拥塞控制、VA-API 零拷贝、音频缓冲缩减、TS 连续性检查放宽、MiExpress 包长变更、NV12 打包缓冲对象池、BLE 扫描节流、X11 剪贴板超时——均以保持已验证的功能与稳定性为优先。

## 验证

- `cargo test --release -p hyperclix-proto`：全部通过（含新增分片重组单测）。
- `cargo build --release -p hyperclixd -p hyperclix-ui` + `npm run build`：通过。
- 实际部署：三路 LAN 会话自连、`CheckEnvironment` 全绿、投屏 cast `status=0`、`status=3` 归零，日志无 ERROR。

## 说明

本项目为个人适配与修复记录，非官方上游分支；上游商标与版权归原作者所有，详见 `LICENSE` 与 `THIRD-PARTY-LICENSES.txt`。

### 稳定性与资源治理（全面审计修复，续）
- `session/actor/sdk.rs`：SDK 分片重组加 `count<=4096`/`index<count`/64MiB 字节上限/5s 陈旧清理，并对畸形分片头、解密失败、缺失分片改为丢弃+告警而非终止通道（根因级防御 OOM）。
- `session/actor/receive/mod.rs`、`transport/lan.rs`、`session/actor/sdk.rs`：畸形 mesh/Physical/Logical/DataFrame 与非法 KCP 数据报降级为告警丢弃，避免单个坏包打死整个物理会话。
- `messages/mirror.rs::FrameDecoder::feed`：帧长与累积缓冲双上限，超限即清空缓冲以恢复（附单测）。
- `wire.rs::mesh`：加 debug 断言守护 u16 长度不变式。
- `call_audio/codec.rs::AudioTsDemuxer`、`camera_ts.rs::PreviewTsDecoder`：pending 缓冲 64KiB 上限 + 0x47 同步重搜，防非对齐 RTP 流无界增长与永久失步（附单测）。
- `pipewire.rs::VirtualCamera::write`：用 `frame_pending` 原子标志合并帧通知，队列上限 1 条。
- `wfd/mod.rs`：IDR 关键帧发送超时/失败仅告警不终止投屏；RTP/RTCP 连续 recv 错误加退避与上限退出。
- `call_audio/pw_io.rs`：`CancelStop` 取消守卫，异步 `start()` 被 abort 时置位 `stopped` 防止 OS 线程与 PulseAudio 流泄漏。
- `features/calling/mod.rs::send_via_phone_channel`：所有退出路径均关闭短时 SDK channel。
- `hyperclixd/src/clipboard/mod.rs::EchoTracker`：仅清理已观测项，避免乱序回声导致旧内容复活。
- `hyperclixd/src/lan_services.rs`：被动 peer 加 token 身份与 32 并发上限，防止旧 accept 任务误删新会话与伪造源无界增长。
- `crates/hyperclix-ui/src/daemon.rs` + `commands/mod.rs`：daemon 重启 owner 消失时复位 `forwarder_started` 并退出旧 forwarder，修复重启后 UI 永久收不到 D-Bus 信号。
- `ui/src/views/viewer/useViewerStream.ts`：onmessage 开头检查 `disposed`，避免卸载后排队帧创建孤立 WebGL renderer；`CameraView.tsx` 清理打开预览计时器。
- `call_audio/sink.rs`：RTSP `sent` CSeq 表裁剪与 OPTIONS 去重；`messages/upgrade.rs`：P2P 角色 u64→u32 用 try_from 防截断误判。

## 验证
- `cargo test --release --offline --workspace`：121 项单测全部通过（含新增分片/TS 重同步/解码恢复回归测试）。
- `cargo build --release -p hyperclixd -p hyperclix-ui` + `npm run build`：通过。
- 实际部署：三路 LAN 会话自连、`CheckEnvironment` 全绿、投屏 cast `status=0`、`status=3` 归零，日志无实质告警。
