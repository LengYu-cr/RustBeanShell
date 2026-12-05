# rbsh 引擎缺陷清单（2026-11-29 审查，交给 rust 侧修复）

来源：对 `native/rbsh/src`（rust 核心）与 `app/src/main/java/me/lengyu/rbsh/engine`（JNI 桥接层）的
只读代码审查。全部条目均给出「位置 / 触发 / 后果 / 修法」，按严重程度排序。
行号以审查当日代码为准，动手前先按关键字重新定位。

**修复后必须做**：rust 侧改动完成后，把 Kotlin 桥接层（`app/src/main/java/me/lengyu/rbsh/engine/*`）
的变化回灌到 QEdge 仓 `c:\Users\ASUS\AndroidStudioProjects\QEdge\app\src\main\java\me\lengyu\rbsh\engine\`，
两仓同名文件是分叉副本，不同步会被下一版同步覆盖。

**回归验证**：QEdge 仓 `rbsh_selftest/` 自检插件（T1~T13 全 PASS 是基线），
重打包后推真机跑一遍，不得引入回归。

---

## A. 崩溃级（会让宿主 QQ 进程直接死）

### A-1 `display` 打印自引用数组/对象无限递归 → 栈溢出 SIGSEGV

- 位置：`native/rbsh/src/interp.rs:703-707`（display 的 Array 分支），
  配合 `interp.rs:4872` 附近 `instance_of(Array, "Object")==true` 放行环状引用。
- 触发（最小脚本）：
  ```java
  Object[] a = new Object[1];
  a[0] = a;
  print(a);   // 或字符串拼接、record 字段自引用
  ```
- 后果：`display` 对 `Rc<RefCell<Vec<Value>>>` 递归无环检测、无深度上限；
  Rust 栈溢出不可被 `catch_unwind` 捕获，直接 SIGSEGV 杀死 QQ 进程。
- 修法：`display`/`stringify` 加深度上限（如 32 层，超限输出 `...`），
  或维护已访问 `Rc` 指针地址的 visited 集合。

### A-2 遍历大集合逐元素取 JNI local ref 不释放 → ART local ref 表溢出 abort

- 位置：`native/rbsh/src/java.rs:742-746`、`java.rs:2024-2028`。
  `from_java_inner` 的 Array 分支已按 256 分帧，这两处逐元素
  `env.get_object_array_element` 后未分帧也未 `delete_local_ref`。
- 触发：脚本 `for (x : someBigList)` 遍历 >512 元素的 List/Map，
  或把 >512 元素的对象数组传给 Java 方法。
- 后果：`local reference table overflow (512 entries)` 直接 abort。
- 修法：与 Array 分支同样按 ≤256 分帧处理，或逐元素 `delete_local_ref`。

### A-3 session 句柄是裸指针地址，销毁后地址复用 → 状态污染 / UAF

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/NativeBsh.kt:63-75`
  （`Box::into_raw(session) as jlong`）+ `native/rbsh/src/lib.rs:128`、`lib.rs:547`。
- 触发：插件 A 会话 destroy 后，插件 B 新建会话，分配器常返回同一地址。
  A 遗留的 hook/Handler 回调持有旧 handle，`isSessionAlive` 按「地址在 liveSessions 里」
  判活 → 判为存活 → 在 B 的会话里按 lambda id 查对象；若此时再 destroy 即 use-after-free。
- 修法：句柄改单调递增 id（不再直接暴露指针地址）；
  `liveSessions` 存 `(addr, generation)` 并在校验时两者都比对；
  兼容层可以让 jlong 高位存 generation 低位存 id，避免改 JNI 签名。

### A-4 `setGlobal`/`defineFunction` 在闸门外读 handle，与 `close()` 并发 → UAF

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/BshEngine.kt:58-70`、
  `NativeBsh.kt:212-228`、`lib.rs:388`（`&mut *(handle as *mut Session)`）。
- 触发：后台线程正在 `setGlobal`/`defineFunction`，另一线程走 `PluginCompiler.stop()`
  → `engine.close()`；`handle.get()` 只判 `==0`，close 认领后 destroy，
  native 侧解引用已释放内存。
- 修法：与 `eval` 同样处理——进 native 前先 `NativeBsh.gate` 内
  `isSessionAlive` 校验再调用，或给 handle 加 AtomicBoolean「已销毁」标记，
  销毁后所有入口直接拒绝。

---

## B. 结果错误（脚本静默算错）

### B-1 每次 eval 清空 lambda 注册表，旧回调全部失效【优先修】

- 位置：`native/rbsh/src/interp.rs:1205`（`run_file` 开头 `self.lambdas.clear()`）、
  `lib.rs:339-355`。
- 触发：eval#1 里 `btn.setOnClickListener(new View.OnClickListener(){...})`，
  之后同一插件再 eval 任意脚本（热更新、菜单重跑都算），点击按钮 →
  "lambda is no longer valid"，在 QQ 调用点抛 RuntimeException。
- 后果：所有已注册到宿主的匿名类/接口代理/lambda 回调按 id 查不到，整体变死。
- 修法：lambda 注册表生命周期与会话一致，不要按 eval 清；
  如需防泄漏，改用弱引用 + 会话销毁时统一清。

### B-2 赋值求值顺序与 Java 相反，OpAssign 下标双重求值

- 位置：`native/rbsh/src/interp.rs:4351-4359`（Assign 先 rhs 后 lvalue 子表达式）、
  `interp.rs:6211-6214`（OpAssign 先 `eval(target)` 再 `assign` 又 eval 一次下标）。
- 触发：
  ```java
  int i = 0;
  a[i++] = i;      // Java 得 a[0]=1；rbsh 得 a[1]=1
  a[idx()] += 1;   // idx() 被执行两次
  ```
- 修法：先求 lvalue 的 base/index 并缓存，再求 rhs，最后写回；
  OpAssign 复用缓存的下标。

### B-3 脚本 varargs 函数传预构造数组被再包一层

- 位置：`native/rbsh/src/interp.rs:924-943`（`bind_params` 恒定把末参重包成数组）。
  `score_call`（1872-1878 附近）其实有「末参整传」加分项，说明意图支持，
  但 bind 阶段没有落实。
- 触发：
  ```java
  int sum(int... xs) { int s=0; for (x : xs) s+=x; return s; }
  int[] a = {1,2};
  sum(a);   // xs 变成 [[1,2]]，报 "operator does not support int and array"
  ```
  `Object...` 参数则静默嵌套不出错，更难发现。
- 修法：`args.len() == fixed+1` 且末参已是同元素类型数组时直接透传，不再包装。

### B-4 闭包捕获是快照克隆，对外层局部变量的写被静默丢弃

- 位置：`native/rbsh/src/interp.rs:2898-2924`（`split_off` 后 `cloned()` 快照捕获）。
  typecheck 也没有 effectively-final 检查。
- 触发：
  ```java
  int c = 0;
  Runnable r = () -> { c++; };
  r.run();
  print(c);   // Java：编译错；bsh：2；rbsh：0（静默丢写）
  ```
- 后果：计数器/累加类闭包全部静默失效。
- 修法（二选一）：捕获改共享 `Rc<RefCell<ScopeMap>>`（接近真实闭包语义）；
  或在 typecheck 阶段禁止对被捕获变量赋值，把静默错变成显式报错（成本低，先做这个也行）。

### B-5 基本类型重载打分不分拓宽/收窄方向

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt:1371-1381`。
- 现状：`arg is Number` 时对 Long/Double/Float/Int/Short/Byte/Char 一律给 3 分，
  方向不参与打分。
- 触发：只有 `f(int)` 和 `f(long)` 两个重载时 `f(1.9)` → double→int 静默截断为 1；
  两者同分时按反射顺序任选，重载解析不确定。
- 修法：按 JLS 拓宽距离打分（int→long 可用且加分、double→int 不可用给 -1），
  拒绝收窄转换。

---

## C. 兼容性缺口（插件 dex / 宿主交互场景）

### C-1 脚本对象传给「插件 dex 接口」形参时按类名重新解析，丢 ClassLoader

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt:1448-1451`。
  ```kotlin
  if (value is ScriptHandle) {
      return if (type.isInterface && !type.isInstance(value)) {
          scriptProxy(value.session, value.id, type.name)  // ← 应传 type 本身
  ```
- 触发：把脚本对象传给形参类型为插件 dex 内接口的方法，如
  `manager.register(脚本对象)`（接口在 loadDex 的 dex 里）。
- 后果：`resolveClass` 在引擎/宿主 loader 上找不到该接口名 →
  "Class or variable not found"；即使找到也是另一份 Class，
  与 `scriptProxyForClass` 生成的代理不相等。
- 修法：改调 `scriptProxyForClass(value.session, value.id, type)`。

### C-2 生成子类缓存只按父类名做键，清缓存/销毁都不清它

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt:71,89`（cache/ctorCache）、
  `JavaBridge.kt:48-52`（`installHostClassLoader`/`clearClassCache` 只清 classCache/methodCache）。
- 触发：插件 A 匿名继承 `com.tencent.*` 某类后停止，插件 B 再匿名继承同名类
  → 缓存键相同命中 A 时代的生成类，其 super 指向 A 时代 loader 的父类
  → 实例交给 B 的 API 抛 ClassCastException；旧 loader 被静态缓存永久强引用（泄漏）。
- 修法：缓存键加入 parent 的 ClassLoader 身份
  （`parent.name + "@" + System.identityHashCode(parent.classLoader)`，
  与 `ReflectCache.typeKey` 同思路）；
  `clearClassCache` 和引擎 `destroy` 时一并清 `SubclassGen.cache`、`ctorCache`、`scriptProxies`。

### C-3 Proxy 缺 default 方法分支与 hashCode 处理

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt:406-421`。
- 触发：`getInterface` 的接口含 default 方法（`Predicate.and`、
  `Iterator.forEachRemaining`），或 Java 容器对代理对象调 `hashCode`。
- 后果：default 方法被当脚本方法查 → "方法不存在"；
  `hashCode` 走脚本查不到 → 返回 null → 调用方 NPE。
- 修法：`method.isDefault` 时用 `MethodHandles.lookup().unreflectSpecial(...)` 回落接口默认实现；
  `hashCode` 显式返回按 session/id 计算的稳定哈希。

### C-4 非 void 代理回调在主线程没有让闸门逻辑（void 有）

- 位置：`app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt:651-670`。
  void 方法在主线程走 `tryEnterGate` 让路，非 void 直接
  `NativeBsh.lambdaCall(...)` 死等。
- 触发：脚本线程持闸门跑长任务时，宿主在主线程调用代理的
  `Comparator.compare` / `Supplier.get` 等有返回值的方法。
- 后果：主线程进入闸门自旋等待 → ANR 风险。
- 修法：非 void 也走 `tryEnterGate(timeout)`，超时抛脚本异常或返回默认值
  （复用 `ScriptDispatcher.toXxx` 的默认值约定）。

---

## D. 待真机验证（修复前先复现确认）

### D-1 `synchronized(脚本对象)` 块内调 `ui()` 可能双方互等

- 位置：`native/rbsh/src/interp.rs:3576-3604`（monitor enter/exit）+ Kotlin 侧 `ui()`。
- 怀疑：脚本线程在 synchronized 块内调 `ui()` 等主线程，若该阻塞点没有走
  `nativeSuspend` 放闸，主线程回调进同一会话卡闸门 → 双方互等到超时。
- 复现脚本：
  ```java
  Object lock = new Object();
  synchronized (lock) { ui(() -> log("in ui")); }
  ```
  同时让主线程有一个进入本会话的回调。
- 验证点：是否 10s 超时抛 IllegalStateException；是则说明该路径未放闸。

### D-2 负索引字符串访问静默返回首字符（轻微）

- 位置：`native/rbsh/src/interp.rs:4570`
  （`s.chars().nth(n.max(0) as usize)`，负索引被夹为 0）。
- 触发：`"abc"[-1]` 返回 `'a'`；Java 语义应抛 StringIndexOutOfBoundsException。
- 修法：负索引直接报错，与 Java 一致。顺手可查 `substring` 等同类方法。

---

## 修复优先级建议

1. **B-1**（eval 清注册表：老插件热重载必踩，影响面最大）
2. **A-1 / A-2**（用户脚本一行代码即可触发崩溃）
3. **B-3 / B-2 / B-4**（静默算错，脚本作者无法排查）
4. **C-1 / C-2**（与当前插件 dex 适配方向直接相关）
5. **A-3 / A-4**（并发窗口小但后果是 UAF）
6. **C-3 / C-4 / B-5 / D-2**（低频场景）
7. **D-1** 先真机复现再决定修法

## 已修勿重做（本轮之前）

- 匿名/命名类继承宿主抽象类时，抽象方法声明在父类实现的接口里漏收
  （`SubclassGen.collectOverrides` 已改为从 `parent.methods` 起收集，双仓已同步，真机 T11/T13 通过）。
- `ReflectCache` 缓存键含 ClassLoader 身份（typeKey）。
- `JavaBridge.clearClassCache()` + loadDex 后清负缓存。
- QEdge 侧 `PluginCallback` 200ms 主线程预算、`registerApiMethods` 白名单、
  Recycler 适配层缓存/校验/兜底（均已在 QEdge 仓落地）。
- `Method.invoke(obj, new Object[]{...})` 摊开语义不支持是**已知未修**的兼容缺口，
  如顺手实现请按 JLS 可变参数规则处理，注意与 B-3 修法互相影响。

## 已修记录（0.2.2，2026-11-29）

按上面的优先级顺序修完，真机探针 27/27 PASS（原 15 条 + bridge 4 条 + 新增 8 条），QEdge 回灌后
`:app:compileDebugKotlin` 通过。

| 编号 | 修法 | 位置 |
|---|---|---|
| B-1 | 三个注册表（`method_refs` / `script_objects` / `lambdas`）改为会话级，`run_file` 不再清；回收挂在 `destroy` | `interp.rs`、`java.rs` |
| A-1 | `display_at` 深度上限 16，自引用数组输出 `[...]` | `interp.rs` |
| A-2 | `to_java` 对象数组填充与 `iterate_inner` 改为 `CHUNK=256` 分帧 | `java.rs` |
| B-3 | varargs 整组透传判断；`coerce_decl` 给字面量数组补组件标记 | `interp.rs` |
| B-2 | `pre_eval_lvalue` 先求左值再求右值；OpAssign 下标只求值一次 | `interp.rs` |
| B-4 | 捕获帧改 `Rc<RefCell<ScopeMap>>` + 执行后 `writeback_from` | `interp.rs` |
| A-3 | 会话句柄改对外单调 id + `sessionHandles`/`sessionIds` 双向映射 | `NativeBsh.kt` |
| A-4 | `setGlobal` / `defineFunction` / `hasFunction` 补判活 | `NativeBsh.kt` |
| C-1 | `ScriptHandle` 收口改传 `Class` 本体 | `JavaBridge.kt` |
| C-2 | 子类缓存键加 loader 身份；新增 `SubclassGen.clearCaches()` 并在全会话销毁时调用 | `SubclassGen.kt`、`NativeBsh.kt` |
| D-2 | 字符串负/越界索引统一抛 `StringIndexOutOfBoundsException: Index N out of bounds for length L` | `interp.rs` |
| 顺带 | parser 支持无类型 for-each `for (x : xs)` | `parser.rs` |

**当时未修、已在 0.2.3 处理**：B-5（重载拓宽打分）、C-3（Proxy default/hashCode）、
C-4（override 非 void 兜底）、D-1（synchronized + ui 互等）。

## 已修记录（0.2.3，2026-11-29）

0.2.2 之后的收尾批次，四条全部处理完。真机探针 27/27 CASES + 4/4 BRIDGE + 1/1 CALLBACK 全 PASS；
QEdge 回灌后 `:app:compileDebugKotlin` 通过，自检插件扩到 T27。

| 编号 | 修法 | 位置 |
|---|---|---|
| B-5 | `scoreOne` 基本类型分支改为「精确装箱 8 分 → 按 `numericWidening` 的拓宽距离 `5-d` → 非数值 Number（BigDecimal/BigInteger/Atomic*）保留旧宽松 3 分 → 其余 -1」；`Double` 的拓宽表为空，double→int/float 等收窄一律 -1 | `JavaBridge.kt` |
| C-3 | 代理 handler 补 `equals`（引用比较 / null / 同会话同 id / 其余交脚本）、`hashCode`（`session*31+id`）、`toString`；`isDefault` 方法走 `defaultOrScript` 调接口默认实现 | `JavaBridge.kt` |
| C-4 | `lambdaInvoke` 主线程分支对 void / 非 void 统一 `tryEnterGate(200ms)`；void 超时改用 `scheduleLambda` 推迟，非 void 超时返回 `defaultValue(returnType)` 并记 `callback-timeout` | `JavaBridge.kt` |
| D-1 | 真机无法复现：`ui()` 等待主线程前已 `releaseGate()`、返回后 `reacquireGate(hold)`，探针 `fix-d1-sync-ui`（`synchronized` 块内 `ui()`）输出 `in-ui`/`done`。结论：不再作为引擎缺陷处理；`ui` action 自己抢同一 monitor 属于用户级锁反转，纯 Java 同样死锁 | — |

### C-3 的 ART 约束（重要）

Android ART 不允许普通 lookup 做 `invokespecial` 调接口默认实现，实测（vivo V2166BA / Android 13）：

- `lookup().unreflectSpecial` → `IllegalAccessException: no private access for invokespecial`
- `lookup().in(declaringClass).unreflectSpecial` → 同样失败（`in()` 把模式降成 public）
- `MethodHandles.Lookup.IMPL_LOOKUP` → `NoSuchFieldException`（ART 已裁掉该字段）
- `privateLookupIn` → `InvocationTargetException`（反射调用不可用）

可行路径只有一个：反射构造 `Lookup(Class, int)` 并传 `allowedModes = -1`（TRUSTED），
再 `unreflectSpecial(m, declaringClass).bindTo(proxy)`。已封装为 `JavaBridge.trustedLookup()`；
若该构造器在其它 ROM 上被裁掉，`defaultOrScript` 会回落脚本方法查找（日志 `default method ... failed`）。

**真机回归修正（同日）**：首版 `equals` 分支写成 `when (val o = real[0]) { p -> true }`，Kotlin 的
`==` 会展开成 `Intrinsics.areEqual(o, p)` → `o.equals(p)`。代理自比较（`pred.equals(pred)`）时
又绕回 handler，形成 `$Proxy.equals ↔ Intrinsics.areEqual` 无限递归，真机 T25 报
`StackOverflowError: stack size 17MB`。已改为 `o === p` 引用比较（`when` 无主题 + identity 优先），
探针新增 `pred.equals(pred)` 断言 `/eq=true`，27/27 通过。

### 重跑路径补 `this`（真机回归）

QEdge 里「首次加载 / 重新加载」走 `eval`（`run_file` 会 push 顶层 `this`）全 PASS，
但「脚本菜单 → 重跑」走宿主 `callFunction(runAll)` 直接调顶层函数，`this_stack` 是空的：
T3/T6/T9/T12/T22/T25 六个用 `this.getInterface(...)` 的用例全报
`this is only available at script top level or in instance members`。

修法（`interp.rs` `call_function`）：进入顶层函数前若 `this_stack` 为空则压入 `script_this`，
返回后弹出并 `flush_out`（重跑时攒批的 `print` 必须吐给宿主）。
真机探针新增 `fix-rerun-callfunction-this`（eval 后用 `engine.callFunction` 调函数，函数体内
`this.getInterface(...)`），输出 `this-ok`，28/28 PASS。QEdge 侧首次加载与菜单重跑均为
`RBSH自检 0.2.3 PASS=27 FAIL=0`（设备 APK 内 so 为 `D6CB7DEC…8915`）。


