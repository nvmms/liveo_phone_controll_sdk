# Liveo Phone Control SDK

嵌入宿主的 Rust 类库，使用 Apache-2.0 许可。没有独立应用、后台服务或 GUI。宿主提供已准备好的外部程序路径，决定何时监听、连接、投屏、读取页面和控制设备。SDK 负责传输协议、会话和子进程回收。SDK 不下载、安装或更新运行组件。

## 接入

在宿主的 Cargo.toml 中按目录结构填写路径。默认只编译公共接口。安卓和 iOS 可以单独启用。

```toml
[dependencies]
liveo-phone-control-sdk = { path = "../liveo_phone_controll_sdk", features = ["android", "ios"] }
```

下面的路径参数由宿主提供。构造适配器时校验文件存在，各程序的协议及能力在实际调用时检查。应用应使用自己验证过的程序路径和版本。所有调用均为阻塞式，GUI 应在工作线程执行，每个设备可使用独立工作线程。

```no_run
# #[cfg(all(feature = "android", feature = "ios"))]
# fn configure(adb: &str, server: &str, host: &str, bridge: &str, reader: &str)
#    -> liveo_phone_control_sdk::Result<()> {
use liveo_phone_control_sdk::{DeviceSdk, android::AndroidAdapter, ios::IosAdapter};
use std::time::Duration;

let mut sdk = DeviceSdk::new();
sdk.register(AndroidAdapter::new(adb)?.with_scrcpy(server)?)?;
sdk.register(IosAdapter::new(host)?.with_bridge(bridge)?.with_reader(reader)?)?;

let report = sdk.discover(); // 单次查询。分别处理 report.devices 和 report.errors
let watcher = sdk.watch(Duration::from_secs(3))?; // 可选，立即发出首份快照
if let Ok(update) = watcher.events.recv() {
    // 将 update.snapshot 交给设备列表，按 added、changed、removed 更新卡片
    let _ = (update.added, update.changed, update.removed);
}
watcher.stop();
# Ok(())
# }
```

### 发现与连接

- 注册和初始化不会扫描设备。手动刷新用 `discover()`，持续监听用 `watch(interval)`。一般只选一种。监听器使用调用时已注册的适配器。
- 每次扫描并行查询各适配器。设备 ID 由适配器名和序列号组成。授权、驱动、锁屏状态依据外部程序可提供的信息映射。仅允许连接 `State::Ready`。连接时再次枚举并精确核对指定 ID，不自动切换到另一台手机。
- 监听器在状态或错误发生变化时推送更新。失败的适配器保留上次设备并在 `snapshot.errors` 中标记，其设备信息可能已过期。成功返回空列表才表示该适配器的设备全部消失。慢消费者会合并中间状态，不应把事件流当作审计日志。
- 释放监听器会请求停止，显式调用 `stop()` 将等待正在执行的扫描结束。监听不控制已有会话。发现设备离线、重新连接或 transport 变化后，宿主应释放旧会话并重新选择设备。
- Android 可显式调用 `AndroidAdapter::with_boot_id_dedup()`。多台在线时，额外读取各设备的 boot ID，同一启动实例只保留 ADB 列表的第一个入口。读取失败时保留各入口。默认不开启额外探测。

### 统一调用

```no_run
use liveo_phone_control_sdk::{DeviceSdk, DeviceId, Point, Result};
use std::time::{Duration, Instant};

fn handle_selected(sdk: &DeviceSdk, selected: &DeviceId, click: Option<Point>) -> Result<()> {
    let mut phone = sdk.connect(selected)?;
    phone.start_mirror()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Some(frame) = phone.next_frame()? {
            // GUI 根据 frame.format 解码或绘制，按实际显示区域换算触控坐标
            if click.is_some() && phone.capabilities().control {
                phone.set_control(true)?;
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // 下面的操作由具体交互触发，SDK 不主动读取内容或点击
    if let Some(point) = click.filter(|_| phone.capabilities().touch) {
        phone.tap(point)?;
    }
    phone.disconnect()
}
```

`capabilities()` 表示当前会话的可用能力，具体调用仍可能因权限或设备变化失败。`control` 表示配置了控制后端，`touch`、`keys`、`input_text` 反映当前是否可以尝试对应输入。截图、节点和前台查询互相独立，按需调用。SDK 不运行 OCR、AI、聊天判断或自动化任务。

单次查询使用 `Device::foreground_app()`。持续查询时，每台设备创建一个 `Device::foreground_reader()`，在独立线程按需调用 `sample(&stop)`。Android 复用 ADB shell，iOS 复用读取进程并匹配每次刷新编号。调用方设置采样间隔，收到 `Ok(None)` 时清除之前的标识。通信异常后下次调用会重新连接。断开设备前将 `stop` 设为 true 并释放读取器。

| 能力 | Android | iOS |
| --- | --- | --- |
| 发现 | 外置 ADB 的 devices -l，含已接入 ADB 的模拟器 | 外置 USB 投屏宿主的 devices 指令 |
| 投屏 | 外置 scrcpy-server 3.3.3，H.264 配置包与视频包 | 外置投屏宿主返回原始 BGRA |
| 截图 | screencap PNG | BGRA，未投屏时临时开启并释放投屏 |
| 点击、长按、滑动、按键 | 开启控制后可用 ADB，连续触点需要投屏 | 首帧后显式开启控制，通过外置触控桥操作 |
| 文本 | 投屏及控制开启后写入并粘贴剪贴板，可单独读写剪贴板 | 需要桥声明粘贴能力并返回匹配回执，不单独读写剪贴板 |
| 前台标识 | 当前窗口包名，无法确定时可能为空 | 外置读取器提供的 appId，可能为空，不保证是 Bundle ID |
| 无障碍节点 | UI Automator XML，保留父索引 | 需要投屏首帧与读取器，当前桥返回可见节点列表，可能不完整 |

- 坐标以当前设备画面左上角为原点。Android 流尺寸取自初始握手，旋转或分辨率变化后应重新开启投屏。iOS 画面尺寸或朝向变化会释放反控，需要重新启用。手势单位为像素和 Duration。Android 独立滑动使用 ADB 屏幕坐标。
- `next_frame()` 返回一份数据或 `None`。Android 按顺序消费 H.264 包，配置包用于初始化解码器，队列有界。iOS 每次调用才请求一帧。宿主负责渲染、帧率和截图存储。流式收帧和阻塞式操作在同一会话内串行执行。
- iOS 从画面最底部 0.5% 内按下时，整段触摸通过 iUsbBridge 的 `edgeSwipe` 通道发送。持续发送同一位置的移动事件可表达停留，松开时发送 `Touch::Up`。系统手势由 iOS 识别。
- 投屏反控就绪且 `keys` 可用时，`type_key(Keystroke::new("A", false, false)?)` 可发送一次完整的按下和松开。参数为键名或实际字符、Shift、Ctrl。支持美式布局的可打印 ASCII、编辑键、方向键和 Ctrl+A/C/X/Z（iOS 映射到 Command）。输入法由用户在手机上手动切换。电脑输入法提交及电脑粘贴可使用 `input_text()`。
- `input_text()` 可能覆盖手机剪贴板，不会按发送键。Android 成功仅表示控制包已写出。iOS 成功表示桥已确认操作。两者都不证明目标应用已收到文本。超时后不要自动重发。
- `nodes()` 提供标准字段、原始属性和 `Snapshot.raw`。iOS 返回读取器提供的 JSON 数据，不补全缺失节点。现有灵跃读取器只覆盖部分应用和控件。SDK 在每次查询时临时启动它，结束后关闭。应用自行决定如何处理敏感数据。
- `Error::Unsupported` 表示缺少对应能力，`NotReady` 表示前置条件未满足或外部程序失败。设备异常时停止使用旧会话。调用 `disconnect()` 可等待投屏退出，丢弃设备对象也会回收子进程。

## 外置组件契约

Android 的构造参数为 ADB 可执行文件，`with_scrcpy` 传入手机侧 server 文件，不能传桌面 scrcpy.exe。启动投屏时会将该文件推送到手机临时目录，并在建立视频和控制连接后移除本次端口转发。ADB 的系统服务由 ADB 自己管理。

iOS 的构造参数为兼容 LyvoIosHost 的外部可执行文件，不能直接传 Core DLL。它用单行 JSON 接收 devices、open、frame、quit 指令，帧响应头后紧随指定长度的像素。可选的 `with_bridge` 传入 iUsbBridge 兼容的 USB v2 程序，`with_reader` 传入兼容 LyvoIosAccessibility 的读取程序。辅助文件应保留各组件自己的目录结构。没有传入时不开启对应能力。外部程序自身可能需要驱动、配对、开发者模式、联网或开发者镜像，由宿主选择并管理。

如需完全替换实现，注册自定义 `Adapter`，返回实现 `Device` 的会话即可。适配器名称须唯一。自定义适配器应为扫描和外部调用设置超时，并在释放会话时回收自己的资源。

## 验证与许可

```sh
cargo test --no-default-features
cargo test --features android
cargo test --features ios
cargo test --all-features
```

双端测试使用临时编译的模拟进程和本机回环连接，不操作手机。可选的只读枚举测试使用环境变量 TEST_ADB、TEST_SCRCPY、TEST_IOS_HOST、TEST_IOS_BRIDGE 和 TEST_IOS_READER。设置后运行 `cargo test --all-features --test discovery external_discovery -- --ignored --nocapture`。该测试只报告数量，零设备也算枚举成功。

SDK 源码采用 Apache-2.0，全文见根目录的 `LICENSE` 文件。本库不包含 ADB、scrcpy-server、iUsbBridge、投屏核心、驱动或节点读取器。外置程序各自的许可与分发条件独立适用。
