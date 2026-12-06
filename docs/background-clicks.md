# 鼠标点击方式与兼容范围

用户已明确允许任务运行时使用真实鼠标。识图点击与独立鼠标事件共用系统输入：切到绑定窗口 → 移动真实光标 → 等待（默认 100 毫秒）→ 按下 → 保持 40 毫秒 → 松开。识图在切换窗口之后进行，光标停留在目标位置，不恢复原位。界面只保留「移动后等待」，范围 0–5000 毫秒；已有任务自动采用新实现，无需重新添加步骤。

| 方式 | 行为 | 适用范围与完成含义 |
| --- | --- | --- |
| 自动（唯一用户入口） | SendInput 移动、等待、按下、保持、松开 | 系统输入；完成只表示系统接收输入，不保证目标业务动作生效 |
| 窗口消息（内部验证） | 投递移动、按下，按指定时间等待，再释放 | 常规 Win32 控件；完成仅说明消息已入队 |
| 同步消息（内部验证） | 用限时 SendMessageTimeout 投递并等待消息处理 | 完成说明消息处理返回，不能证明业务动作生效 |
| 控件操作（内部验证） | UI Automation Invoke / Toggle / Select | 只保留内部验证入口，不参与用户任务的自动选择 |

按住时间默认 40 ms，与用户可配的「移动后等待」不同。取消发生在移动等待期间，不发送 Down/Up；取消发生在按下之后，仍尝试释放本次按下的键，释放失败至多重试三次，不重复按下。移动事件只移动真实光标，不点击。

点击前检查窗口身份、前台、位置/尺寸、遮挡、鼠标捕获及按键状态。启动修饰键和鼠标键需松开，等待可取消、最长两秒。Windows 不允许切到目标时明确停止；识图期间失去前台不重新激活并点击旧结果。光标被用户移动或目标限制时停止点击。自动按键仍使用原有后台消息机制。

部分应用忽略后台鼠标消息，系统输入可覆盖其中一部分。SendInput 仍受 UIPI 和目标输入处理方式限制，不保证所有应用支持。新日志 `workflow_system_mouse` 分别记录 move/down/up、目标坐标、系统实际插入数量和错误码；`inserted=1` 只说明系统接受该事件。没有驱动或目标进程注入。后台调试仍不操作用户真实键鼠。

来源（2026-12-06 查阅）：

- [Microsoft PostMessageW：异步队列与 UIPI](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-postmessagew)
- [Microsoft SendInput：插入结果及 UIPI 限制](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)
- [Microsoft SendMessageTimeoutW：处理确认与超时](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendmessagetimeoutw)
- [Microsoft WM_LBUTTONDOWN：客户区坐标和按钮状态](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-lbuttondown)
- [Microsoft UI Automation Invoke](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomationinvokepattern-invoke) 与 [线程要求](https://learn.microsoft.com/en-us/windows/win32/winauto/uiauto-threading)
- [Microsoft GetAsyncKeyState：物理鼠标状态](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getasynckeystate) 与 [Raw Input](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-raw-input)
- [AutoHotkey ControlClick：控件选择、非激活方式与兼容限制](https://www.autohotkey.com/docs/v2/lib/ControlClick.htm)

## 有反馈但无动作的案例

- [Stack Overflow，2016](https://stackoverflow.com/questions/39069360/how-can-i-send-a-message-to-another-program-without-triggering-wm-mouseleave-aft)：提问者明确写按钮有点击动画但预期动作不发生，示例只发 Down，评论提醒 Up。该帖没有已验证解法；本项目原先已经发送 Up，不能直接套用。
- [pywinauto #1153，维护者回复](https://github.com/pywinauto/pywinauto/issues/1153#issuecomment-986275749)：后台按键有效、消息 click 无效、真实 click_input 有效。维护者指出目标可能不处理窗口鼠标消息，库测试通过不代表所有应用支持；后续目标确认为游戏。本次在用户授权后采用系统输入，但该案例不证明用户目标必然支持。
- [Stack Overflow，2024](https://stackoverflow.com/questions/77905251/how-to-simulate-mouse-click-using-c-by-send-postmessage-win32api-in-a-game)：文字和移动似乎有效，Down/Up 无效，即使每步插入 100 ms、Spy++ 消息相似仍失败。这是反例，不能把 100 ms 说成通用解决方案。
- [Stack Overflow，已接受答案](https://stackoverflow.com/questions/3443325/sendmessage-wm-lbuttondown-up-works-on-buttons-but-not-window/3443518#3443518)：计算器按钮 HWND 可响应，发给主窗无效；父窗不自动把鼠标消息转给坐标所在子控件。本项目保留子控件定位与坐标转换。
- [pywinauto #1117](https://github.com/pywinauto/pywinauto/issues/1117#issuecomment-939425635)：维护者说明 UIA click 是 invoke，可能把窗口带到前台。因此没有 SetForegroundWindow 并不等于第三方控件操作绝无前台副作用；自动后台流程已移除该途径。

## “请求的资源正在使用中”

该文本对应 [ERROR_BUSY 170](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--0-499-)，HRESULT 为 0x800700AA。用户已确认在任务/识图时出现，但现存日志未保留该错误的调用阶段，根因尚未复现。

截图并发现在等待同一个截图租约，可取消，整体最多等 4 秒；原生调用未退出前不启动第二个捕获。明确的 WGC 临时忙/共享冲突错误最多重试两次，等待 50/100 毫秒，失败才走原有 PrintWindow。不会重放已执行的键盘或点击，也不重试已经开始的 UIA 动作。记录 task/step、WGC/原生截图/控件操作阶段与原始错误，供真实错误再次出现时定位。

xcap 0.9.8 的帧回调内部会丢失部分原始错误并表现成收帧超时；应用外层日志不能恢复这类内部错误。不能仅凭中文报错断言 GPU 被占用，也没有证据要求关闭用户的其他截图软件。

新版诊断集中在 `%APPDATA%\AutoKey-Rust\logs\diagnostic.log`。记录 task/step、截图返回结果与耗时、匹配分数/中心、接收 HWND/PID/控件类、客户区坐标和尺寸、移动/按下/松开的各自结果与完整错误链。文件最多 4 MiB，约保留 24 小时，同类高频事件限流汇总；不记录持续自动按键的每次输入或截图正文。

## 2026-12-07 用户日志核对

收到的日志目标类为 `MapleStoryClassTW`：9 次 move/down/up 均入队，接收 HWND 与绑定 HWND 相同。没有发送第二条“回到原位”的移动消息，程序也没有保存/恢复真实光标位置。目标绘制的光标可能短暂使用消息坐标，随后又根据系统指针刷新；这是与现象相符的解释，尚未验证目标内部输入机制。不能仅凭类名认定 Raw Input、DirectInput 或特定拦截机制。

同时确认了同一客户区坐标被多余屏幕往返转换改变：识图中心 `(399,1109)`，消息坐标却是 `(399,1108)`。修复保留同一 HWND 的原始客户区点，仅对子窗口转换，并同步调整路由和几何校验。该 1 像素偏差真实存在，但不能据此断定它导致整个应用不响应。

新增低频 `workflow_mouse_environment`：记录点击前后系统指针坐标（只读）、前台归属、目标 DPI/感知模式，明确 `cursor_write=false action_acknowledged=false`。界面将鼠标任务结果显示为“已发送，应用响应未确认”，避免把入队当成业务成功。此份用户日志没有 `0x800700AA`；错误为一次剪贴板 `0x80070005`、未绑定提示和一次识图超时。

## 第二份日志与 DPI 排除实验

第二份日志新进程 PID 26820 / build_epoch 1796580403 确认运行了坐标修复版。目标前台/后台都有投递成功但用户报告动作未生效；点击前后真实光标分别保持 `(1982,468)`、`(686,707)`、`(856,590)` 不变。可以排除程序恢复真实光标，不能把前台状态单独认定为原因。

目标为 DPI_UNAWARE、截图 2049×1152，曾怀疑 150% 缩放导致逻辑坐标混用。但在本机隐藏的 DPI_UNAWARE 1366×768 窗口上，实际异步队列实验表明：PMv2 下按原实现发送物理坐标，接收方的 move/down/up 均得到正确逻辑坐标 `(267,739)`，原实现也能使隐藏子复选框实际切换。若先手动转为逻辑坐标、仍在 PMv2 下 PostMessage，则接收方得到错误的 `(178,493)`，发生二次缩放。该试验修改已撤回，保留回归测试；未发布该方案。同步方式的实验结果不能替代默认异步队列方式的验收。

因此目前只证实该目标对现有后台消息没有用户期望的响应，尚未确定其具体输入机制；不要声称已证实 Raw Input、反作弊或 DPI 故障。用户随后明确回复“允许任务运行时使用真实鼠标”，本次据此接入系统输入。后台调试约束持续有效，尚未在用户的目标应用上验证新输入是否生效。
