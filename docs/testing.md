# winflow 开发测试

推荐流程是增量编译、固定证书签名、重启固定开发应用。Rust 代码修改需要重启；
配置面板里的两个参数已有运行时更新能力。暂不引入动态库热加载。

## 为什么重复授权

`package.sh` 默认使用 ad-hoc 签名；其默认 designated requirement 可能是
`cdhash H"..."`，二进制变化后这一条件也变化。仅固定 Bundle ID、应用名称或
路径不足以保证 TCC 复用授权。证书签名使系统能按稳定的代码身份识别更新。
固定身份通常可避免因重编译产生的重复授权，但不能保证绕过 macOS 自身的重新
确认、权限撤销或系统策略。首次开发应用授权仍需用户在系统设置完成。

## 一次性准备

1. 执行 `./dev.sh doctor` 查看可用代码签名身份。
2. 已有 Apple Development / Developer ID Application 证书时，使用其 SHA-1。
   仅供本机测试也可在「钥匙串访问 → 证书助理 → 创建证书」创建固定的
   `winflow Development` 证书：身份类型为 Self Signed Root，证书类型为
   Code Signing，保存在登录钥匙串。若系统不将它列为有效代码签名身份，
   在该证书的信任设置中仅配置 Code Signing 信任，再检查 `doctor`。
   保留同一证书及其私钥，不要每次构建重新创建。组织设备以管理策略为准。
3. 把 `security find-identity -v -p codesigning` 中对应的 40 位 SHA-1 设置为：

   ```bash
   export WINFLOW_SIGN_IDENTITY='此处替换为证书的40位SHA-1'
   ```

   可保存在个人 shell 配置中；不要把证书私钥提交到仓库。首次 codesign
   可能请求钥匙串访问私钥，这与屏幕录制授权是两个不同提示。
4. 从菜单退出正式版 winflow，执行 `./dev.sh run`。在系统设置中给
   `~/Applications/winflow-dev.app` 授权辅助功能和屏幕录制，然后重新运行。
   正式版与开发版是独立身份，首次授权各自完成；不要同时运行两个 HID tap。

脚本不会创建证书、改 TCC 数据库、执行 `tccutil reset`、使用 sudo，或终止正式版。
每次真实应用启动仍保留原有权限检查及提示。

## 日常迭代

```bash
./dev.sh test                    # 单元测试，不启动窗口切换器
./dev.sh run                     # debug 增量构建 → 签名 → 替换 → 重启
./dev.sh run --show              # 两秒后打开面板；Esc 关闭
./dev.sh run --panel             # 验证配置面板
./dev.sh logs                    # 另一个终端查看日志
WINFLOW_DEV_RELEASE=1 ./dev.sh run # 验证实际优化构建的性能
./dev.sh stop                    # 仅停止固定路径的开发进程
```

默认 debug 构建适合逻辑迭代，性能、延迟和体积验收使用 release。
`--show` 是显式开发入口，不模拟正常的 ⌘ 按住/松开交互，热键行为必须手动验证。
`run` 返回表示启动请求已发送，不表示权限通过或 UI 验收通过；查看日志中的
`permissions OK`、tap 启动及错误记录，并检查实际画面。

开发构建在 `target/dev`，打包产物在 `dist/dev/winflow-dev.app`。
日常只从安装路径启动，不在 dist、target、Applications 之间切换测试入口。
日志为 `~/Library/Logs/winflow-dev.log`，设置为
`~/Library/Application Support/winflow-dev/settings.conf`。
`build` 只构建和验证，不安装、不重启。安装前验证旧应用的 designated requirement，
防止误换证书；证书更换需明确迁移身份并重新检查授权。

验证权限是否可复用：首次授权后，做两次不同内容的构建，分别执行 `run` 和
`doctor`；确认代码哈希变化、证书身份条件保持兼容，两个版本都能截图和拦截
热键且不要求重新授权。此步骤必须在实际授权后的机器上执行，单元测试不能证明。

## 测试分层与验收

| 层次 | 执行方式 | 覆盖范围 |
|---|---|---|
| 常规回归 | `./dev.sh test`；PR CI | 布局、过滤、MRU、状态机、日志轮转等；不运行 ignored 的真实 tap 测试 |
| 真实桌面 | 固定签名开发应用 | 截图、系统热键、AX 激活、跨显示器/Space 和权限 |
| 性能与发布前 | release 开发应用 | 首帧延迟、常驻内存、长时间运行、休眠恢复 |

当前 `live_disabled_notifications_reenable_tap_with_null_event` 是 ignored 测试，
需要单独的系统事件监听权限；不放进普通 CI，也不能假设 `cargo test` 的临时
测试二进制继承开发应用权限。普通测试里创建 CGEvent 不会向系统投递按键。

桌面与休眠问题的手工检查表（修复前可作为复现步骤）：

- 当前桌面重复唤出；分别测试轻点与长按、Esc、松开 ⌘ 激活。
- A → B → A，分别立即返回和停留 15 秒再返回，观察是否先黑后亮、列表跳动。
- 保持面板打开时切桌面；两个显示器分别切 Space，检查窗口范围与选择目标。
- 仅关闭/恢复屏幕，以及系统睡眠 → 唤醒 → 解锁；立即、2 秒后、60 秒后唤出。
- 记录时间、是否有标题/选中框、黑图数量、多久恢复；对齐应用日志。

日志现在包含 `workspace lifecycle`、`capture environment`、`capture ok`、
`unavailable/transparent/dark`、`discard obsolete`、缓存命中及淘汰原因。
用事件时间和 epoch 对齐恢复过程，不记录窗口标题或图像内容。
测试使用合成截图结果和可控时间覆盖“失败不覆盖好图、旧任务丢弃、恢复重试”、
缓存预算/TTL、睡眠原因重叠及桌面去抖；还通过实际 CoreGraphics 位图验证
alpha 字节格式。纯状态测试不能替代真机睡眠、权限和多显示器验证。

预期：睡眠暂停截图，恢复后短暂稳定检测再预热，不等 45 秒；透明帧保留旧图
并退避重试。完全不透明的近黑图只能作为可疑信号，恢复期三次短重试后允许
提交，避免误伤真实黑色窗口。跨桌面旧图保留最多 5 分钟，像素缓存预算
32MiB（不是进程总 RSS，合成图及在途截图另占内存）；超过预算可淘汰活跃图。
暂无缓存时显示“预览暂不可用”。桌面过渡保持面板尺寸，显示更新提示，
不允许点击旧桌面的目标；松开 ⌘ 仍立即关闭。

已有 `WINFLOW_RENDER_OUT` 只导出进程的第一次合成，可能正好是尚未预热的首帧；
不能用这一张图判定最终截图成功。动态恢复问题应观察实际多帧结果和日志。

## 正式打包

`WINFLOW_SIGN_IDENTITY=<证书SHA-1> ./package.sh --install --open` 可使用固定
证书签名正式包；未设置时仍使用 ad-hoc，兼容现有 release 工作流。
由 ad-hoc 正式版首次迁移到证书签名，也可能需要重新授权。

## 交互与预览优化回归

```bash
cargo test --locked
cargo run --locked --example render_smoke -- /tmp/winflow-render-smoke.png
cargo build --release --locked
```

`render_smoke` 是 debug 专用离屏检查：使用合成窗口和生成位图，不创建事件 tap、
不抓取其他应用、不显示面板或抢焦点，也不绕过真实应用启动权限检查。
它检查 AppKit selector、CGImage/NSImage retain 路径、卡片可访问性标签，
以及同一视口内连续 120 次选择更新不重新合成底图。输出 PNG 包括原生选中框
和卡片标题，不包含底部详情、操作说明或额外留白。耗时仅代表离屏合成场景，不作为真实切换延迟或 RSS 指标。

新增自动覆盖：加载期间累计导航、反向首次唤出、Esc 与松键竞态、预算淘汰补图、
60 个窗口视口可达性、上下最近列、窗口增删保留位置、不同显示器上的无标题窗口。

真机验收仍须使用固定签名开发应用：

- 80ms 内按多次 Tab，再松开；加载期间按方向键、Esc、Enter。
- Esc 后立即重新按热键；快速切换连续执行；面板打开时切换两种模式。
- 双显示器同应用窗口、同界窗口、空标题独立窗口，以及 AX 无响应应用。
- 切换后 50/150ms 内点击同一应用的另一个窗口，检查旧补焦不覆盖新操作。
- 60+ 窗口下导航到首尾，滚轮/鼠标/键盘混用，标题区域点击。
- 当前桌面普通窗口增删保持已有位置；真正切 Space 时清除旧目标；睡眠恢复。
- VoiceOver 逐窗口读取应用/标题/选中状态和触发按钮；超出视口的卡片操作。
- 默认 45s 是后台间隔；面板打开时选中及邻近最多约 750ms 刷新，其他可见卡片
  最多约 3s 刷新（更短的用户设置仍优先），失败仍遵守退避。32MiB 为像素缓存
  上限，分级分配预览清晰度，焦点附近优先高清；原图、底图、AppKit 缓存另计。

建议 release 实机记录：热键到首帧、松键到实际聚焦、导航 p95、首帧预览命中率、
空闲/交互 CPU、RSS 和截图失败次数。不能用 `cargo test` 证明以上系统交互指标。
