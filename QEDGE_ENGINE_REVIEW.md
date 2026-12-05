# QEdge 插件引擎迁移审查（rbsh 替换 BeanShell）

审查对象：`C:\Users\ASUS\AndroidStudioProjects\QEdge` 工作区未提交改动
范围：`PluginCompiler` / `PluginMethod` / `PluginCallback` / `PluginManager` / `MsgData` / 新增的
`ScriptAdapters`、`ScriptRecyclerAdapters`、`me.lengyu.rbsh.engine.*` 副本、`jniLibs/librbsh.so`、
`qqinterface` 的 RecyclerView stub、`build.gradle.kts` / `proguard-rules.pro`。
不包含：`coldrain/features/**`（11 日之前的既有功能代码）。

本文只给结论和修法，按优先级排序，各自认领修改。

---

## 0. 结论

迁移方向正确，生命周期收尾比 BeanShell 时代完整。有 **4 个 P1（会卡 UI / 崩溃 / 泄漏）**、
**4 个 P2（稳定性与兼容性）**、**2 个清理项**，以及 1 个需要提前定下来的**双仓同步策略**。

---

## 1. 已核对通过，不用改

| 项 | 证据 |
| --- | --- |
| JNI 符号完整 | `jniLibs/arm64-v8a/librbsh.so` 导出的 `Java_me_lengyu_rbsh_engine_NativeBsh_*` 与 `NativeBsh.kt` 的 11 个 `external fun` 一一对应，不存在 `UnsatisfiedLinkError` |
| 混淆 | `proguard-rules.pro` 已 `-keep class me.lengyu.rbsh.engine.**` |
| 引擎关闭顺序 | `PluginCompiler.stop()`：`removeCallbacks → api.releaseHooks → callback.shutdown → engine.close → engine = null` |
| 错误回传 | `eval` 返回码 + `lastError`（`synchronized` 写入、eval 前清零）+ UTF-8 读取脚本 |
| 菜单监听器 | `removeMenuListenersForItem` 按 item 反注册，重启不堆积 |
| 闸门可重入 | `NativeBsh.gate` 是 `ReentrantLock`，`loadJava` 在 worker 上重入 eval 不会自锁 |
| `hookAfter` 形参改 `Function1` | 正确。`LambdaHandle` 只有形参声明为接口时才会被代理成 Proxy，`Object` 形参会 ClassCastException |
| bsh 包删除 | 全模块已无 `import bsh.*` / `bsh.Interpreter` 残留 |
| Receiver / Timer 实现 | 用宿主真实子类，`RECEIVER_EXPORTED` 分支正确，Timer 是 daemon，单任务异常不外溢 |

---

## 2. P1 — 必须修

### P1-1 `sendMsgListener` 在主线程同步跑脚本 → 死等 / ANR

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/PluginCallback.java:64-100`
- 现状：`sendMsgListener` 直接调 `engine.callFunction("getMsg", content)`。`BshEngine.callFunction`
  会把任务 submit 到 worker 线程并 `future.get()` **同步等待**。
- 后果：
  1. QQ 点发送通常在主线程 → 整段脚本执行期间主线程被占住；
  2. 脚本里若调 `JavaBridge.ui(...)`（post 到主线程并等 latch），就是**主线程等脚本、脚本等主线程**，
     10 秒后 `ui()` 超时抛 `IllegalStateException`，表现为点发送后界面冻 10 秒；
  3. `getSummary` 这类真正会走网络/耗时逻辑的脚本，直接把发送动作阻塞数秒。
- 说明：BeanShell 时代是原地执行，`ui()` 会命中 `Looper.myLooper() === main` 的 inline 分支，所以没暴露。
  另外新模型顺带修掉了旧版 `NameSpace` 被「发送路径 + 回调线程」并发访问的竞态，**不要回退成原地执行**。
- 建议：
  - 在 `sendMsgListener` 里判断 `Looper.myLooper() == Looper.getMainLooper()`：是主线程就
    `runOnBackground`（先放行原消息，脚本算完再走「撤回 + 重发」或返回值注入），不要 `await`；
  - 或者给 `callFunction` 加一个「主线程上限」（例如 200ms，超时就放弃本次拦截并记 error），
    保证最坏情况不阻塞输入；
  - 无论选哪个，都要保证 `catch` 里不会把异常抛回 QQ 的发送栈。

### P1-2 `PluginCompiler.start()` 存在 native 会话泄漏窗口

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/PluginCompiler.java:103-119`
- 现状：`engine = BshEngine.create(host)`（103）之后依次 `setGlobal`、`registerApiMethods`，到 119 行才
  `info.setRunning(true)`。中间任何一步抛异常，`catch` 里的 `stop(false)` 会因 `!info.isRunning()`
  直接 return（`PluginCompiler.java:163-164` 的守卫），`nativeCreate` 出来的句柄永远不会 `nativeDestroy`。
- 建议：`setRunning(true)` 提前到 103 行 create 成功之后；或 catch 里显式
  `if (engine != null) { engine.close(); engine = null; }` 后再走原有清理。

### P1-3 `registerApiMethods` 把内部管理方法也注册成了脚本全局函数

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/PluginCompiler.java:336`
- 现状：遍历 `PluginMethod` 的全部 public 方法 `defineFunction(name, api, name)`，因此脚本可直接调用：
  - `releaseHooks()`（`PluginMethod.java:1422`）——一次性撤掉本插件所有 hook / timer / 广播，
    而插件状态仍是 running，表现是「插件莫名失效」；
  - `unregisterReceiver(...)`、`loadJava(...)`、`sleep(...)` 等原本的宿主内部入口。
- 建议：加白名单，或在不想暴露的方法上加 `@Internal` 注解并在此处跳过；至少把 `releaseHooks`、
  `unregisterReceiver` 排除。

### P1-4 Recycler 适配层的回调时序与空值

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/api/ScriptRecyclerAdapters.java:66-80`
- 现状（三个回调走的路径并不相同）：
  - `getItemCount()` 返回 `int`（非 void）→ 走 `NativeBsh.gate.locked` 的阻塞分支。主线程上脚本正在
    跑长任务时，这一路会真的把列表卡住；
  - `onBindViewHolder()` 是 **void** → 闸门被占时不会阻塞，而是走 `scheduleLambda` 推迟到稍后执行；
    副作用是执行时 `position` 可能已经失效（滚动 / 复用），绑定写到错误的位置上；
  - `onCreateViewHolder()` 若脚本返回 `null`，`new Holder(null)` 交给 RecyclerView 时，androidx
    `ViewHolder` 的 itemView 非空检查抛的是 **`IllegalArgumentException`**（`itemView cannot be null`）。
- 建议：
  - `getItemCount` 由宿主侧缓存一个 `int`（脚本通过 `setItemCount` 主动更新），不在 UI 线程穿透脚本；
  - `onBindViewHolder` 在真正绑定前校验 `holder.getBindingAdapterPosition()` 与传入 `position` 是否
    一致，不一致就跳过本次绑定，避免延迟执行写错位置；
  - `onCreateViewHolder` 返回 null 时兜底返回一个 `new FrameLayout(parent.getContext())`，
    并记录一条 error，绝不把 null 交给 `ViewHolder`。

---

## 3. P2 — 稳定性与兼容性

### P2-1 全局单线程 Timer 被所有插件共用

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/api/ScriptAdapters.java:33`、`:102-116`
- 问题：`static final Timer` + `scheduleAtFixedRate`，任一定时回调里做阻塞 IO / 长脚本，会串行拖住
  **所有插件**的定时任务。现在 `sleep()` 也是脚本 API（`PluginMethod.java:1078`），在定时回调里
  误用非常容易。
- 建议：一个插件一个单线程 `ScheduledExecutorService`，任务随插件 stop 一起 `shutdownNow`；
  或在 API 文档里明确「定时回调禁止阻塞」。

### P2-2 `loadJava(path)` 相对路径会失效

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/api/PluginMethod.java:124-137`
- 问题：`new File(path)` 直接按进程 CWD 解析，老插件写 `loadJava("main.bsh")` 会 `FileNotFoundException`。
- 建议：`!file.isAbsolute()` 时用 `new File(info.getDirPath(), path)` 兜底。

### P2-3 hook 回调的 null 与类型兼容

- 位置：`app/src/main/java/me/lengyu/qedge/plugin/api/PluginMethod.java:1375`（`hookAfter`）、`:1389`（`hookBefore`）
- 问题：
  - `callback == null` 时，Kotlin 形参的非空检查（`Intrinsics.checkNotNullParameter`）抛
    `NullPointerException`；`runWithErrorHandle` 只把异常 log 后原样 rethrow，所以它会回到调用方脚本、
    表现为脚本层报错，**不会直接崩 QQ**。但报错文案是 Kotlin 内建信息，插件作者看不出该怎么改
    （BeanShell 时代 `getMethod(..., null)` 只是不调用）；
  - 形参从 `Object` 收窄成 `Function1` 后，只有脚本 lambda 会被代理；传脚本对象 / 自定义回调对象会
    直接匹配失败或 ClassCastException。
- 建议：入口判空（null 时记 error 并返回 null，不要落到 `checkNotNullParameter`）；对老插件做一轮回归，
  确认没有传非 lambda 的用法。

### P2-4 `loadJava` 触发嵌套 eval，会作废外层脚本的 proxy

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/NativeBsh.kt:173-182`
- 问题：`loadJava` 从脚本内调用时，会在 worker 线程上重入 `nativeEval`；`eval` 每次都
  `JavaBridge.clearScriptProxies()`，把**外层**脚本此前创建的 lambda / 脚本对象 id 全部作废。
  若外层脚本在 `loadJava` 之后仍然使用之前注册给 Java 的回调，会静默返回 null。
- 说明：闸门是 `ReentrantLock`，不会死锁；native 侧是 `unsafe { &mut *(handle as *mut Session) }`
  重入，属于设计层面需要显式支持的点，不是这一版引入的 bug。
- 建议：给 proxy 缓存加「代次 / evalDepth」，只清理当前层；或在文档里明确
  「`loadJava` 之后不要再使用之前创建的回调对象」。

---

## 4. 清理项

1. `app/libs/` 下的 `dexmaker-2.28.5.jar`、`dalvik-dx-9.0.0_r3.jar` 没有被任何 gradle 依赖引用
   （`app/build.gradle.kts` 没有 `fileTree("libs")`，`libs.dalvik.dx` 也已移除），是死文件，删除即可。
   注意：搬桥落地后 DexMaker 会重新成为有效依赖，届时按 gradle 坐标引入，不要靠这两个 jar。
2. `PluginManager` 每次成功启动都整文件重写 usageCount，频率低可以接受，但建议合并到一次写入。

---

## 5. 双仓同步策略（需要先定）

QEdge 的 `me/lengyu/rbsh/engine/` 是 rust 主干的**分叉副本**，当前差异：

| | rust 主干 | QEdge 副本 |
| --- | --- | --- |
| 子类桥（`SubclassGen` / `nativeSubclassCall` / `SubclassGen.resolve`） | 有（P0 已在真机 PASS 3/3） | 无 |
| `liveSessions` / `isSessionAlive` / `sessionHooks` | — | 有 |
| `mainWaiting` + `nativeSuspend` / `nativeResume`（主线程等闸门时脚本主动退让） | — | 有 |

`librbsh.so` 与 QEdge 的 Kotlin 声明是匹配的（11 个符号），所以现在能跑；但两边会持续分叉。
建议：

1. 以 rust 主干为唯一源，QEdge 侧只保留 `PluginCompiler` / `PluginMethod` 这类宿主适配层；
2. 每次同步时同时更新 `engine/*.kt` 与 `jniLibs/*/librbsh.so`，并用符号比对脚本自检；
3. 下一轮同步（P1：返回值 / super 槽 / 带参构造器）完成后，QEdge 的
   「匿名类只能实现接口」这条限制（`PluginMethod.setOutlineProvider` 的注释）就可以去掉，
   `OutlineFunction` 这类临时接口也能收敛回 `new ViewOutlineProvider(){...}`。

---

## 6. 建议回归清单（改完按这个验）

1. 启动 / 停止插件各 3 次，确认无泄漏：`nativeCreate` 次数 == `nativeDestroy` 次数，且菜单项数量不增长。
2. 发送消息路径：脚本 `getMsg` 里分别调 `ui{...}`、`sleep(3000)`、纯字符串处理，确认主线程不冻结。
3. 已有插件全量加载，检查 `takeLastError` 是否有 `ClassCastException`（重点看传非 lambda 的 hook 用法）。
4. 定时任务：两个插件同时 `scheduleTimer`，其中一个回调里 `sleep(2000)`，确认另一个不被饿死。
5. 删除 / 重装插件后，残留 hook 与广播不再回调到已销毁会话（无 native 闪退）。
6. Recycler 示例：脚本返回 null view、以及脚本在做长任务时滚动列表，两个场景都不崩、不卡死。

---

## 7. 修订记录

### v2（QEdge 窗口逐条核对后修正）

1. **P1-4**：`onBindViewHolder` 实为 `void`，闸门被占时走 `scheduleLambda` 推迟，副作用是 `position`
   可能错位，不是主线程阻塞；`getItemCount()` 才是非 void 的阻塞路径。已改写现状描述，并补一条
   「绑定前校验 `getBindingAdapterPosition()`」的建议。
2. **P1-4**：`onCreateViewHolder` 返回 null 后，androidx `ViewHolder` 抛的是
   `IllegalArgumentException`（itemView 非空检查），已由 `IllegalStateException` 更正。
3. **P2-3**：删除「NPE 冒到宿主」的过重表述。实际是 Kotlin 非空形参 `checkNotNullParameter` 抛 NPE，
   `runWithErrorHandle` 只 log 后原样 rethrow，最终表现为脚本层报错，不会崩 QQ；保留「文案对插件作者
   不可读」这一点。
4. **清理项**：删除原第 2 条（`MsgData` 的 `case 6`）。该段是本次新增能力 —— 改动前表情元素根本没进
   msg，不存在文案回归；原第 3 条提为第 2 条，结论计数 3 → 2。

已确认无异议：P1-1 / P1-2 / P1-3、P2-1 / P2-2 / P2-4、清理项 1 与 3、第 1 节 9 条、第 5 节双仓差异表。

`.so` 符号核对（本轮确认值）：QEdge `librbsh.so` 11 个 `Java_me_lengyu_rbsh_engine_NativeBsh_*`
符号 / 1,166,592 B；rust 主干 12 个 / 1,188,064 B，多出的一个是 `nativeSubclassCall`。
