# 手动移入窗口时的意外 Alt 与疑似 ESC 排查

审查日期：2026-12-05（北京时间）。行为基线：`d7ddec7`。本次只增加隔离诊断测试和报告，发布版行为没有改变。

用户确认 UU 与 VMware 两处都出现过，要求仅从两项目源码和调用链分析，不继续真实环境检测。现行需求是：**切屏宏发送左 Alt 并触发 AutoKey 启停属于预期；异常是没有触发宏、没有按 Alt，只手动移动鼠标进入另一边时，出现意外 Alt 效果。用户未确认 AutoKey 的运行状态变成停止。**

## 结论与证据边界

**手动移动鼠标后出现 Alt 效果的来源尚未确定。** 两项目没有把普通鼠标移动直接转换为新的 Alt Down 或 Alt Up 的路径。此前复现的“切屏宏发送左 Alt → AutoKey 启停”是正常需求，不能用它解释未触发宏时出现的 Alt 效果；此前将其定性为冲突并建议过滤宏 Alt 的结论撤回。

**已确认并离线复现一条残留状态隐患，但它只影响 AutoKey 的启停判断。** 旧 Alt Down 没有过期时间，鼠标移动也不取消；后来到达的同来源 Alt Up 可与它配对，停止真实调度引擎。AutoKey 的低级键盘钩子对这两枚 Alt 都返回“继续传给下游”，没有拦截或重新发射。测试没有向绑定目标窗口发送 Alt，不能解释目标应用里出现的 Alt 效果。这个候选序列要求先前曾收到 Down、Up 丢失或延迟、后来又收到 Up；两个项目源码不能证明 UU／VMware 在移入时实际补发了那个 Up，因此不能定为用户现场根因。

已知的主动 Alt 出口也有边界：TinyMouseMacro 只有执行配置中的 KeyPress／KeyCombo 步骤时才会调用 SendInput；普通鼠标移动、前台状态恢复和重装快捷键钩子不生成 Alt。AutoKey 自动调度通过 PostMessage 投递配置的虚拟键；当前本机两份配置的主键／组合前缀均无 Alt。输入钩子对收到的物理或注入 Alt 只做启停判断并继续传递。故当前代码和配置没有一条“手动鼠标移动 → AutoKey/TinyMouseMacro 主动发出 Alt”的链路。目标应用的 Alt 效果可能由外部输入源或第三方远程转发造成，但仅凭这两个项目不能断定是哪一个。

**疑似 ESC 的来源尚未查明。** 当前三个切屏方案与 AutoKey 两份配置均无 ESC；另一个宏方案含三处 ESC，但未发现它在疑似异常时运行的日志。不能把它直接认定为来源，也不能将某个界面动作等同于实际收到 ESC。

## 提交和发布基线

- 关联聊天《扩展按键并审查项目》对应独立仓库 `E:\Project\Common\auto-key-rust`；`auto-key` 是另一个旧 C# 仓库。
- 开始排查时，`HEAD`、`origin/main` 和实时 `ls-remote` 均为 `d7ddec7c3d0aed249e928ebd6eb25a0179b91d69`；远端只返回 `main`，没有待交付的代码分支。
- `dist/AutoKeyRust.exe` 与 `target/release/AutoKeyRust.exe` 的 SHA-256 相同：`FD2A40DB8AD65286E8D71F861FC3E3738293A2CA03E2B8CD8B297DD3EC9CA055`。
- 未跟踪的 `autokeyrust.txt` 是先前明确保留的历史讨论，已在 `c8fcf69` 中退出版本管理。本地 blob 与 `stash@{0}:autokeyrust.txt` 同为 `55a89d4ec4fd808762d7b603180b6eaf87d4c97a`，本次保留原文件和 stash。

## 宏发送左 Alt 的预期启停机制

1. `%APPDATA%/TinyMouseMacro/macros.json` 中实际启用的“上”（Shift+Z）、“右”（Shift+C）均为点击、等待 300ms、左 Alt；“中”（Shift+X）为左 Alt、等待 300ms、点击。三者的 Alt 步骤均为 `Type=6`（KeyPress）、`KeyCode=164`（0xA4）、`KeyModifiers=0`，定时均为 0。
2. `../tiny-mouse-macro/MacroExecutor.cs` 的 KeyPress 分支调用 `SendKeyPress`：按下，等待约 35ms，再在 finally 中释放。`PlaybackInput.cs` 构造键盘包并调用 `SendInput`，输入携带 `InputThread.cs` 定义的 `MacroInputTag=0x544D4D31`。按下和松开沿用同一扫描码，左 Alt 的扫描码不是 ESC。
3. TinyMouseMacro 的实际日志记录了切屏时发送左 Alt，例如 2026-12-05 22:21:53.905（右）、22:22:07.464（中）、22:22:09.877（上），均标为远程窗口，随后记录已提交并松开。这些记录证明本机执行过发送；日志明确没有验证客户机是否接收。
4. `src/hook.rs::handle_keyboard` 识别 `LLKHF_INJECTED`，但仍为注入左 Alt 建立手势。`KeyboardState::alt_up` 检查按下／松开同源、无其他输入、前台仍属同一进程；没有排除 TinyMouseMacro 的来源标记。
5. 当上述条件成立时，`finish_alt` 发送 `HookAction::Toggle`，`HookAction::dispatch` 发送 `AppCommand::ToggleRunning`。
6. 调度运行期间，`src/engine.rs::queued_control` 或 `wait_for_control` 接收该命令后调用 `alt_stop`，记录 `source=left_alt result=stop_requested` 并返回 `Control::Stop`。

以下实现细节保证该预期链路：

- `MainForm.RunWithCancellationAsync` 会等触发宏的 Shift 等修饰键实际松开，`MacroExecutor.EnsureModifiersReleased` 又在发送前检查修饰键。因此“Shift+Z 触发方案”并不意味着回放的是 Shift+Alt；最终回放的恰是 AutoKey 用于启停的单独左 Alt。
- `DesktopSwitcher.IsRemoteProcess` 将 `GameViewer`（UU）与 VMware 进程纳入同一处理；`PlaybackSession` 在远程按键松开后，交接焦点前保证至少 100ms 等待，原本的 300ms 延迟计入其中。方案“中”先在远程窗口发完 Alt，再切走；“上／右”先点击目标、等待，再发 Alt。这些顺序使 Alt Down/Up 常常处于同一前台应用，符合 AutoKey 的手势条件。

TinyMouseMacro 自己的 `HotkeyService.KeyboardCallback` 和 Raw Input 处理会识别并跳过 `MacroInputTag`，防止回放反过来触发自己的宏；AutoKey 接受宏 Alt 是当前需求，应保留。

若 AutoKey 运行在同一 Windows 宿主机，SendInput 与低级钩子的程序内链路已由配置、代码及隔离实验闭合。若 AutoKey 运行在 VMware 客户机或 UU 远程端，中间还存在 `SendInput → VMware/UU 捕获与转发 → 客户机输入 → AutoKey`；这部分属于第三方程序，两个项目没有它们的实现，无法单靠两项目证明是否保留 injected 位和来源标记。但 AutoKey 同时接受 injected 与非 injected 的成对单独左 Alt，因此转发后即使变成非 injected，也仍满足其控制条件。这解释了两个环境都可能出现，不能保证第三方每次都确实转发成功。

该过程只解释执行宏时的预期启停。它不能解释本次明确未触发宏的鼠标移动异常。

普通前台切换本身不改变绑定代际，也不直接停止自动调度。另有独立停止路径：全局右键拖动达到 8px 会重绑松开处窗口，改变绑定代际并停止旧调度；当前三个切屏方案没有右键拖动，未获得该路径导致本次异常的现场证据。

## 手动移动鼠标的调用链与候选机制

### 两项目没有普通移动直接触发停止的路径

- AutoKey 的 `mouse_proc → HookState::handle_mouse` 对 WM_MOUSEMOVE 不生成任何动作。按钮按下与滚轮只取消 Alt 手势；右键 Up 需先有右键 Down 且移动达到 8px 才 Bind。普通左键不会重新绑定或发 Stop。
- TinyMouseMacro 的鼠标钩子不处理 WM_MOUSEMOVE；鼠标位置定时器只读坐标并更新标签。远程前台／捕获恢复链是 `RecoverKeyState → RequestRemoteReconnect → ReconnectForRemote`，只同步内存键态、重装键盘钩子和记日志，不调用 RunMacro 或键盘输出。
- TinyMouseMacro 的已有快捷键回调会异步投递到 UI，所以已经匹配的旧触发理论上可晚执行，但没有触发就不会凭空生成。当前三步切屏方案不满足单步方案的外部调用／排队条件；定时均为 0。

### 候选一：旧 Alt Down 接上迟到的 Up

`AltPress` 只存 injected 与开始前台，没有时间戳、按下年龄或超时限制。鼠标移动不取消它，前台变化也没有主动清理；松开时只比较开始和结束前台是否同 PID，中途切走再切回不会留下记录。

可重复的程序内启停误判序列是：

1. 先前收到 Alt Down；没有收到它对应的 Up。
2. 此后只移动鼠标，可离开再回到原窗口；不产生 Toggle。
3. 后来出现同来源 Alt Up，起止前台属于同一应用。
4. `KeyboardState::alt_up → finish_alt → HookAction::Toggle → AppCommand::ToggleRunning → engine::alt_stop`，自动调度停止。

离线测试把事件 time 从 1000 改为 121000（模拟 120 秒间隔，没有真的等待），真实 handler 仍接受；injected=true 和 false 均成立。额外隐藏窗口实验还走到真实引擎并确认 Stop。这证明没有有效期校验，**不证明第三方会补发 Up，更不证明用户的那次就经历了这一序列，也不证明目标应用会因此收到一枚新 Alt**。测试中的中途 HWND 切换发生在同一测试进程，未覆盖真正的跨进程往返；源码只比较起止 PID 的限制另由代码审查确认。

### 候选二：旧右键 Down 接上迟到的 Up

`right_drag_release` 也只保留起点，没有时间戳或超时。移动本身不会 Bind；若旧 Down 残留，后来收到一个距离较远的右键 Up，才会生成 Bind，修改绑定代际并停止旧任务。这也已做状态测试，但仍依赖实际收到额外的右键 Up，不能拿它解释严格只有移动的事件序列。

### 必须区分自动调度停止和输出中断

- 自动调度固定启动时的接收 HWND；普通前台切换不改变 is_running。
- 手动连发／手动组合依赖绑定窗口的前台与控件焦点。前台或焦点变化会暂停／释放这部分输出，**不会将自动调度 is_running 变成 false**。
- 如果第三方进入窗口时销毁重建固定接收子窗口，`AutomaticReceiver::post → owns_keyboard_target` 会报错，调度按发送失败停止；绑定根窗口身份失效也会在检查时停止。这些条件从源码可确定，第三方是否发生窗口重建无法从两个项目证明。

若 UI 已变回“启动／已停止”，应分析命令、绑定或发送失败；若仍显示运行中而目标不响应，应分析接收控件、手动焦点门控或第三方是否消费消息。上述两类都不能替代用户最新描述的“意外 Alt 效果”；仅有停止实验不能直接复现该现象。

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

该预期启停实验通过，证明的是正常 Alt 控制能力。依赖中的既有 `DummyStorage` dead_code 告警仍存在。

新加入 `mouse_moves_alone_do_not_toggle_bind_or_create_alt`、`old_alt_down_survives_mouse_moves_and_pairs_with_late_up`、`late_right_release_can_complete_an_old_binding_drag_but_move_cannot`；以及单独运行的 `old_alt_down_and_late_up_after_mouse_moves_stop_the_real_engine`。鼠标处理函数只做保持行为相同的提取，以便测试调用；没有加入取消、过滤或超时修复。

当前验证结果：常规测试 121 通过、0 失败、10 忽略；两个隐藏窗口启停诊断测试已单独运行，均通过。格式与 diff 检查通过。未替换发布 EXE、未过滤宏 Alt、未改变生产运行行为。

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

没有同期输入与停止原因，不能从旧日志区分本次属于残留 Alt、重绑、发送失败还是只有输出中断。按用户约束，本轮不要求或开展新的真实环境检测，只给出源码可证实结论与剩余不确定性。

## 运行行为的处理边界

保留物理 Alt、远程 Alt 和切屏宏 Alt 的正常启停能力，不能过滤宏来源标记来“修复”这次尚未归因的异常。若后续针对已确认的残留状态隐患修复，应约束旧按下的有效期及配对／焦点连续性，并回归长按与 35ms 宏回放；不能把这种防护完成等同于用户现场根因已被证明。

本次没有更改用户方案、移除业务 Alt、修改全局热键或替换运行中的程序。

## 本机证据留存

原始日志快照、SHA-256 清单、与本问题有关的宏步骤摘要、因果实验输出位于被 Git 忽略的 `logs/input-audit-20261205/`。日志可能包含用户窗口句柄与活动信息，未提交到远端。报告中的时间均来自本机日志，时区为北京时间。
