# 切屏误停与疑似 ESC 排查

审查日期：2026-12-05（北京时间）。行为基线：`d7ddec7`。本次只增加隔离诊断测试和报告，发布版行为没有改变。

用户随后确认 UU 与 VMware 两处都出现过，并要求后续仅从两项目源码和调用链分析，不继续真实环境检测。

## 结论与证据边界

**已复现一个实际配置会触发的跨项目冲突：TinyMouseMacro 的切屏方案会注入单独左 Alt，而当前 AutoKey 将这一输入视为启停命令。** 隔离实验经过真实键盘处理函数、动作分发和真实调度引擎，证实这类输入能停止正在运行的调度。

这足以确认冲突机制，不能据此追认用户历史上每一次停止。当前机器检查时没有 AutoKeyRust、旧 C# AutoKey 或 Window Weaver 进程；TinyMouseMacro 正在运行。保留的两项目日志没有共同时间段，也没有远端／虚拟机内的同期证据。

**疑似 ESC 的来源尚未查明。** 当前三个切屏方案与 AutoKey 两份配置均无 ESC；另一个宏方案含三处 ESC，但未发现它在疑似异常时运行的日志。不能把它直接认定为来源，也不能将某个界面动作等同于实际收到 ESC。

## 提交和发布基线

- 关联聊天《扩展按键并审查项目》对应独立仓库 `E:\Project\Common\auto-key-rust`；`auto-key` 是另一个旧 C# 仓库。
- 开始排查时，`HEAD`、`origin/main` 和实时 `ls-remote` 均为 `d7ddec7c3d0aed249e928ebd6eb25a0179b91d69`；远端只返回 `main`，没有待交付的代码分支。
- `dist/AutoKeyRust.exe` 与 `target/release/AutoKeyRust.exe` 的 SHA-256 相同：`FD2A40DB8AD65286E8D71F861FC3E3738293A2CA03E2B8CD8B297DD3EC9CA055`。
- 未跟踪的 `autokeyrust.txt` 是先前明确保留的历史讨论，已在 `c8fcf69` 中退出版本管理。本地 blob 与 `stash@{0}:autokeyrust.txt` 同为 `55a89d4ec4fd808762d7b603180b6eaf87d4c97a`，本次保留原文件和 stash。

## 左 Alt 的完整机制

1. `%APPDATA%/TinyMouseMacro/macros.json` 中实际启用的“上”（Shift+Z）、“右”（Shift+C）均为点击、等待 300ms、左 Alt；“中”（Shift+X）为左 Alt、等待 300ms、点击。三者的 Alt 步骤均为 `Type=6`（KeyPress）、`KeyCode=164`（0xA4）、`KeyModifiers=0`，定时均为 0。
2. `../tiny-mouse-macro/MacroExecutor.cs` 的 KeyPress 分支调用 `SendKeyPress`：按下，等待约 35ms，再在 finally 中释放。`PlaybackInput.cs` 构造键盘包并调用 `SendInput`，输入携带 `InputThread.cs` 定义的 `MacroInputTag=0x544D4D31`。按下和松开沿用同一扫描码，左 Alt 的扫描码不是 ESC。
3. TinyMouseMacro 的实际日志记录了切屏时发送左 Alt，例如 2026-12-05 22:21:53.905（右）、22:22:07.464（中）、22:22:09.877（上），均标为远程窗口，随后记录已提交并松开。这些记录证明本机执行过发送；日志明确没有验证客户机是否接收。
4. `src/hook.rs::handle_keyboard` 识别 `LLKHF_INJECTED`，但仍为注入左 Alt 建立手势。`KeyboardState::alt_up` 检查按下／松开同源、无其他输入、前台仍属同一进程；没有排除 TinyMouseMacro 的来源标记。
5. 当上述条件成立时，`finish_alt` 发送 `HookAction::Toggle`，`HookAction::dispatch` 发送 `AppCommand::ToggleRunning`。
6. 调度运行期间，`src/engine.rs::queued_control` 或 `wait_for_control` 接收该命令后调用 `alt_stop`，记录 `source=left_alt result=stop_requested` 并返回 `Control::Stop`。

还有两个加强该解释的实现细节：

- `MainForm.RunWithCancellationAsync` 会等触发宏的 Shift 等修饰键实际松开，`MacroExecutor.EnsureModifiersReleased` 又在发送前检查修饰键。因此“Shift+Z 触发方案”并不意味着回放的是 Shift+Alt；最终回放的恰是 AutoKey 用于启停的单独左 Alt。
- `DesktopSwitcher.IsRemoteProcess` 将 `GameViewer`（UU）与 VMware 进程纳入同一处理；`PlaybackSession` 在远程按键松开后，交接焦点前保证至少 100ms 等待，原本的 300ms 延迟计入其中。方案“中”先在远程窗口发完 Alt，再切走；“上／右”先点击目标、等待，再发 Alt。这些顺序使 Alt Down/Up 常常处于同一前台应用，符合 AutoKey 的手势条件。

TinyMouseMacro 自己的 `HotkeyService.KeyboardCallback` 和 Raw Input 处理会识别并跳过 `MacroInputTag`，防止回放反过来触发自己的宏；AutoKey 没有对应排除。根本冲突是两应用没有区分“用户控制启停的 Alt”与“切屏方案回放给业务窗口的 Alt”。

若 AutoKey 运行在同一 Windows 宿主机，SendInput 与低级钩子的程序内链路已由配置、代码及隔离实验闭合。若 AutoKey 运行在 VMware 客户机或 UU 远程端，中间还存在 `SendInput → VMware/UU 捕获与转发 → 客户机输入 → AutoKey`；这部分属于第三方程序，两个项目没有它们的实现，无法单靠两项目证明是否保留 injected 位和来源标记。但 AutoKey 同时接受 injected 与非 injected 的成对单独左 Alt，因此转发后即使变成非 injected，也仍满足其控制条件。这解释了两个环境都可能出现，不能保证第三方每次都确实转发成功。

该过程解释了“没有物理按 Alt 也停止”：切屏宏代为发送了 Alt。它也解释了条件性：其他输入打断、修饰键仍按着、Down/Up 前台所属进程改变、钩子未接收等情况会拒绝该手势。因此一次切屏不是无条件必停。

普通前台切换本身不改变绑定代际，也不直接停止自动调度。另有独立停止路径：全局右键拖动达到 8px 会重绑松开处窗口，改变绑定代际并停止旧调度；当前三个切屏方案没有右键拖动，未获得该路径导致本次异常的现场证据。

## 隔离因果实验

运行命令（PowerShell，工作目录为仓库根）：

```powershell
$env:AUTOKEY_APPDATA_ROOT = Join-Path $env:TEMP 'autokey-causal-probe-20261205'
cargo test --locked tiny_mouse_macro_alt_stops_the_real_engine_without_sending_escape -- --ignored --nocapture --test-threads=1
```

测试位于 `src/hook.rs`，只在 `cfg(test)` 下覆盖前台与异步键态观测。测试没有安装全局钩子，没有调用 SendInput，没有激活 VMware、UU 或其他用户窗口。真实引擎绑定本次创建的隐藏子窗口。

- 先用按钮命令启动真实引擎，确认隐藏窗口已经收到 S。
- 直接向真实 `handle_keyboard` 送入 `LLKHF_INJECTED`、扫描码 0x38、`dwExtraInfo=0x544D4D31` 的左 Alt Down/Up。
- 单独 Down 不产生切换；完整 Down/Up 产生 Toggle，再通过真实 dispatch 令真实引擎停止。
- 无配对的 Up、Alt+A 均不产生切换；物理来源 Alt 作为正对照仍能停止。
- 本实验输出仅有 S，没有 ESC；前台 HWND 和光标位置的起止快照相同。这是起止比较，不是连续桌面监测。

结果：通过。常规测试同时为 118 通过、0 失败、9 忽略；忽略项中的本次因果实验已单独执行通过。格式检查和 diff 检查通过。依赖中的既有 `DummyStorage` dead_code 告警仍存在。

另外独立编译 TinyMouseMacro 源码，并用临时控制台宿主反射调用 `PlaybackSelfTest.Run`（没有调用应用 Main 或完整 UI 自测）。47 项离线回放检查全部通过：包括 vmware 与 GameViewer 两组“左 Alt Down/Up 先于焦点交接和点击”、远程松开后的 100ms 交接等待、扫描码 0x38 的左 Alt 数据包、取消时释放按键。该测试使用 FakeDesktop/FakeInput，只操作内存模型，不发送全局输入、不切换真实窗口。输出保存在 `logs/input-audit-20261205/tiny-offline-playback.txt`；临时构建目录回收，没有部署 TinyMouseMacro。

实验边界：输入事件直接调用处理函数，没有实测 Windows 全局投递、UU 转发或 VMware 客户机接收；它验证当前应用内部因果，不能替代原故障现场的双端同期观测。

另做了 45 秒只读全局 Alt／ESC 观察，未捕获到相关事件。该观察始终调用下一钩子，不吞键、不注入输入；因窗口内没有样本，不能据此支持或排除任何来源。观察结果同样保存在本机证据目录。

## ESC 的单独核查

- AutoKey 的 `src/input.rs` 向经过身份核验的绑定 HWND 投递 `WM_KEYDOWN/WM_KEYUP`，没有停止时自动发送 ESC 的分支，没有全局 SendInput／keybd_event 输出。
- TinyMouseMacro 的鼠标定位、焦点交接和解除 ClipCursor 路径不发送 ESC；`IsWindowSwitch` 对 Alt+Escape 的判断仅分类已有组合，不生成 Escape。`keybd_event` 只有声明，没有调用。AutoKey 的 lParam 随机化保留扫描码及键态，WM_KEY 消息的虚拟键仍来自配置，也不把 Alt 转成 ESC。
- 当前 `%APPDATA%/AutoKey-Rust/configs/1.json`、`默认.json` 的主键和组合前缀均不含 27（ESC），循环次数均为 -1，当前选中“默认”。这些结论只覆盖当前机器当前配置。
- TinyMouseMacro 的“上／右／中”没有 ESC；“5号快捷栏开永恒碎片”的第 37、133、180 步含 `KeyCode=27`。该方案有 349 步、重复 23 次、定时为 0、未绑定快捷键。现存活动日志没有证明异常时运行了它。
- Window Weaver 的代码支持配置 Escape，但检查时未运行，未发现它参与本次切屏的证据；不能仅凭它具有按键发送能力归因。

## 为什么旧日志不能证明同一次现场

`%APPDATA%/AutoKey-Rust/logs/app.log` 最后写入为 2026-12-04 00:21:24，含多次 `press=received → release=accepted → stop_requested`。TinyMouseMacro 保留日志最早为 2026-12-04 19:39:14，两者不重叠。

AutoKey 的旧日志还含 `release=injected_ignored`，当前源码没有这个标签；旧 startup 标记的提交为 `58c0ad66e15a`。`build.rs` 只记录构建时 HEAD，没有 dirty 标记，因此不能把旧日志的版本等同于当前版本。低级钩子的 injected 位本身也不能识别发送进程。

要追认下一次现场，需要在实际运行 AutoKey 的机器记录同一会话中的 Alt 来源标记、接收决定、停止原因，以及 ESC 的输入／输出方向，并与切屏日志关联。远端软件可能不保留来源标记，此时还需要发送端与接收端的同期证据。

## 修复方向

优先阻止带 TinyMouseMacro 来源标记的宏回放 Alt 触发 AutoKey 控制命令，同时让它继续交给目标窗口；保留实际远程输入和物理 Alt 启停。不能直接忽略所有 injected 输入，因为当前兼容远程按键的设计依赖它。若问题发生在客户机且标记被远程链路丢弃，应进一步区分控制命令与宏业务输入，再定修复方案。

本次没有更改用户方案、移除业务 Alt、修改全局热键或替换运行中的程序。

## 本机证据留存

原始日志快照、SHA-256 清单、与本问题有关的宏步骤摘要、因果实验输出位于被 Git 忽略的 `logs/input-audit-20261205/`。日志可能包含用户窗口句柄与活动信息，未提交到远端。报告中的时间均来自本机日志，时区为北京时间。
