# 测试入口

日常开发运行受影响的用例或测试包。跨模块改动、准备合并时集中运行一次完整离线测试。纯测试精简和历史整理只验证保留或修改的回归，并核验生产源码一致性。

```powershell
cargo test --manifest-path test/Cargo.toml -p test-ui
cargo test --manifest-path test/Cargo.toml --workspace
```

默认用例只保留并推送必要的核心行为、兼容性和真实故障回归。优先扩充已有文件，用数据表合并同类输入，复用已有覆盖。严禁提交与原版 Electron 文案逐字死锁等脆弱对比测试、人工出图、整页遍历或一次性诊断，临时验证留在本地，结论写入工作区 `schedule.md`。小调整不重复运行全量、live 和压力测试。

## GitHub CI

CI 在 `main`、`test-*` 分支推送（纯 `.md` 文档改动自动跳过）、PR 更新与手动触发（`workflow_dispatch`）时运行，只执行格式检查、Clippy 与轻量核心离线测试包：

```powershell
cargo test --manifest-path test/Cargo.toml -p test-core -p test-store -p test-i18n -p test-lyrics -p test-omni -p test-library -p test-player
```

`stress` 和 `live` 是单独的本地入口，通过显式特性和 `--ignored` 启用。

Linux MPRIS 使用独立 `mpris` CI job：`cargo clippy -p folia-media --all-targets -- -D warnings` 与 `cargo test --manifest-path test/Cargo.toml -p test-media`。需要 `dbus-daemon`；用例自行启动临时会话总线，不读取桌面总线或真实设置，检查服务发现、属性类型、控制消息、本地 PNG 封面、变化信号、多实例及总线重启重连。UI 的暂停导航和停止契约并入 `test/ui/session.rs`。未覆盖具体 Wayland compositor 的窗口激活策略或 Noctalia UI。

## 长时间资源回归

```powershell
cargo test --release --manifest-path test/Cargo.toml -p test-ui --features stress panel_text_survives_long_monet_playback -- --ignored --nocapture --test-threads=1
cargo test --release --manifest-path test/Cargo.toml -p test-visual-lumiere --features stress atlas_over_a_whole_song -- --ignored --nocapture --test-threads=1
cargo test --release --manifest-path test/Cargo.toml -p test-visualizer --features stress nebbia_gpu_300_frames -- --ignored --nocapture --test-threads=1
```

莫奈图集回归默认运行 24000 帧，覆盖历史上第 21298 帧出现的溢出。`FOLIA_ATLAS_FRAMES` 可指定正整数用于短程检查，结束时关闭工作台，再将播放主视图与全新渲染器比较。完整时长回归应使用默认帧数。

## 本机窗口验证

Windows 遥控器的完整窗口探针在独立的非输入桌面运行，不切换用户桌面；使用临时设置、静音音频和同一套 `Shell::boot`/HostRenderer。验证主窗最小化时的共享帧钟、小窗关闭释放、穿透解锁、向上展开队列及透明表面的 alpha，并打印 CPU、工作集、私有内存与更新间隔。以下命令关闭测试包默认的开发 API，探针使用生产特性；最后一个可选参数是临时截图与指标输出目录。

```powershell
cargo run --release --manifest-path test/Cargo.toml -p test-render --no-default-features --features stress --bin remote-window-probe -- "$env:TEMP/folia-remote-probe"
```

该探针只验证 Windows；不在基础 CI 执行。完整主窗口的不同歌词样式和真实桌面合成性能应另外测量，不能把探针数字当作整款应用的性能结论。

## 真实服务检查

```powershell
cargo test --manifest-path test/Cargo.toml -p test-omni --features live -- --ignored --nocapture
```

这些用例访问真实平台，应在需要验证对应接口时按用例名称筛选运行。默认离线测试使用本地 HTTP fixture。

## 视觉参考

自动像素回归使用的 PNG 和元数据随测试维护，参考图更新需显式生成并审查变化。
