# rbsh 引擎性能热点与优化建议

对象：`/sdcard/下载/rust-bsh/native/rbsh/src/`（Rust 引擎）+ `JavaBridge.kt`（Kotlin 反射层）
日期：2026-12-18

> 说明：本文的「开销」是按代码路径数出来的 JNI 往返次数和堆分配次数，**不是实测耗时**。文档 8.2 已有基准（纯脚本空循环 ≈ 227 万次/秒，跨桥静态调用 ≈ 149 万次/秒），本文只针对那轮优化之后仍存在的热点。每条都给了验证方法，建议改前后各跑一次。

---

## 0. 一句话结论

**现状（2026-12-19）：第 2、3 节列出的热点都已处理完**，没有待做的条目。改完的写在各节的状态里；3.1 的 `MethodHandle` 实测更慢，已撤回；收益低的几处小项搁置，列在本节末尾。

主要改动和实测结果（同一台 Redmi 真机）：

| 类别 | 改动 | 实测耗时 |
|---|---|---|
| Java 调用返回值 | 返回值分类随值一次取回，少一次 JNI（2.2）；装箱改走 `valueOf`（2.1） | 没有拆开量；提速未实测 |
| 高频方法内联 | `StringBuilder.append` / `toString`、`List.size` / `isEmpty` / `get` / `add`、`Integer` / `Long.valueOf` 不再经过反射（3.2） | `list.get(0)` 30 万次 2510 → 约 920 ms |
| Java 对象的持有方式 | 全局引用换成按会话的句柄表（2.3） | 持平：`new Object()` 20 万次 781 / 755 → 760 / 760 ms，`list.get(0)` 20 万次 438 / 435 → 465 / 473 ms |
| 值与名字的堆分配 | 字符串、参数名、候选函数表、函数体改为 `Rc` 共享（2.4、2.5、2.7、2.12） | 提速未实测 |
| 脚本函数调用 | 作用域改成固定槽位加哈希溢出区（3.3） | `fib(24)` 175 → 154 ms；3 个 `String` 参数的函数调用 593 → 547 ms |
| 闭包代理的回收 | 没逃逸的靠引用计数释放，逃逸的弱化后随 Java GC 回收（2.12） | 不涉及耗时；循环 6 万次创建并逃逸的 `Runnable` 代理全部回收 |

句柄表一组用与 release 等价的 bench 包量，各两轮；其余各项在新增 bench 构建类型之前量，所用构建类型没有记录，每项一到两轮，轮间波动约 ±8%。

仍然搁置的小项：

- `byte` / `short` 实参装箱仍走构造器（2.1）。
- `TypeRef.raw` 仍是 `String`，带类型的参数每次调用克隆一次类型（2.5）。
- 白名单之外、会原地改写引用类型数组的方法，调用后脚本里仍是旧数据（2.10）。
- 帧里还有裸 lambda 捕获同一帧时，同帧的代理不释放；`Closure.params` 每次求值仍克隆（2.12）。
- 重载打分时空实参的 -1 分可能被其余实参盖过（3.2）。
- 没有做「按槽位索引直接写」的 AST 改造（3.3）。

---

## 1. Java 方法调用的完整路径（以 `list.get(i)` 为例）

| 步骤 | 位置 | JNI 往返 | 堆分配 |
|---|---|---|---|
| 1. 装箱实参 `i` | java.rs `box_prim` → `new Integer(I)` | 1（NewObject） | 1 个 Integer（见 §2.1） |
| 2. 建实参数组 | `args_array` | 2（NewObjectArray + Set） | Java 侧 1 个 Object[] |
| 3. 方法名转 JString | `new_string(env, method)` | 1 | Rust 侧 UTF-16 转换 |
| 4. 拼上下文 | `format!("invoke {method}")` | 0 | 1 个 String（**成功路径也分配**） |
| 5. 调桥 | `call_bridge("invoke")` | 1 | Kotlin：`Method.invoke` 装箱 + 可变参数数组 |
| 6. 回写实参 | `sync_args_back`（无数组实参直接返回） | 0 | 0 |
| 7. 判定返回值类型 | `from_java_inner` → `object_kind` → `typeTag` | **1** | 0 |
| 8. 保留返回值 | `as_object` → `new_global_ref` | **1** | Rust 1 个 GlobalRef；离开作用域时再 1 次 DeleteGlobalRef |

一个 `list.get(i)` 循环每轮 **7 次 JNI + 1 对全局引用**，其中步骤 7、8 与调用本身无关，是所有返回对象的调用都要付的固定税。`sb.append(x)` 这类返回 `this` 的调用已经在步骤 8 前短路（`is_same_object`），其他调用没有。

---

## 2. 热点清单

### 2.1 装箱用构造器而不是 `valueOf`，小整数每次都新分配
**状态：已完成（2026-12-19）。** `java.rs` 的 `Wrapper` 缓存改存 `valueOf` 的静态方法 ID，`box_prim` 改调 `valueOf`（`Boolean`、`Integer`、`Long`、`Double`、`Float`、`Character`，`Byte` / `Short` 的缓存项同步改成 `valueOf` 签名）。`byte` / `short` 的实参装箱（`box_narrow`）仍走构造器，脚本里很少见，未改。
真机结果：自检新增 `perf-box-ctx` 5 条，其中 `list.get(7)` 与 `Integer.valueOf(7)` 的 `identityHashCode` 相等（改之前不相等），各包装类型转字符串的值不变，`ROUND2 166/166`，崩溃 0 条。**提速没有做改前改后对比，未实测。**
副作用：脚本装箱出的小整数与 Java 自己装箱的是同一个对象，`==` 的结果更贴近 Java 语义。
**位置**：java.rs `box_prim`（缓存里存的是 `wrapper_of(c, k)` 的 `(I)V` 构造器）
**问题**：`new_object_unchecked(&w.cls, w.ctor, …)` 每次都 `new Integer(i)`。Java 的 `Integer.valueOf` 对 -128..127 有缓存，`Character`/`Boolean`/`Short`/`Byte` 同理。循环变量、数组下标、小常量几乎都落在这个区间。
**建议**：缓存里改存 `valueOf` 的 `JStaticMethodID`（`(I)Ljava/lang/Integer;`），`box_prim` 改调静态方法。
**验证**：`for (int i = 0; i < 1000000; i++) { list.get(i & 255); }` 改前后对比耗时与 GC 次数。

### 2.2 ★ 返回值类型判定多一次 JNI
**状态：已完成（2026-12-19）。** 按下面的「低成本」方案改了，容器换成对象而不是数组：Kotlin 侧 `JavaBridge` 新增线程局部的 `RetHolder`（`tag` / `value` 两个公开字段）和 `invokeRet` / `callStaticRet` / `newInstanceRet` / `getFieldRet` / `getStaticFieldRet` 五个入口，返回值时顺手填好分类；Rust 侧 `call_bridge_ret` 一次取回分类和值，`from_java_inner` 拆成「取分类」和「按分类转换」（`from_java_kind`），上述五个调用点不再调 `typeTag`。`typeTag` 仍保留给其余路径（数组元素、`classObject` 等）。字段 ID 取不到时退回按普通对象处理。
真机结果：自检新增 `perf-ret-rc` 10 条（整型、长整型、浮点、布尔、字符、字节、短整型、字符串、null、数组、普通对象、字段读取、异常信息），`ROUND2 181/181`，崩溃 0 条。`list.get(0)` 30 万次现在是 2510 ms（约 8 µs 一次，单次测量，没有做改前改后对比，**提速未实测**）。
副作用：每个线程的 `RetHolder` 会一直引用最近一次返回值，直到下一次调用覆盖。
**位置**：java.rs `object_kind` → `call_bridge_int("typeTag")`；每个 `from_java_inner` 都调
**问题**：Kotlin 侧 `invoke` 已经知道被选中 `Candidate` 的 `Method.returnType`，但只把裸对象交给 Rust，Rust 只能再问一次。
**建议**（二选一）：
- **低成本**：`call_bridge` 返回一个 Kotlin 侧线程局部的 `Object[2]{tag, value}`，Rust 一次取回 tag 和值。每次调用少 1 次 JNI，零额外分配（数组复用）。
- **更彻底**：`Candidate` 缓存里记录 `returnType`，对原始类型 / String 直接在 Kotlin 侧装箱成 Rust 认得的标记类型；Rust 侧 `typeTag` 只在 `Kind::Other` 路径保留。
**验证**：在 Kotlin `typeTag` 加计数器，跑一段典型脚本，看它占 `invoke` 次数的比例（预期接近 1:1）。

### 2.3 ★ 每个返回对象都变成全局引用
**位置**：java.rs `as_object` → `new_global_ref`
**状态：已完成（2026-12-19）。** 按下面的长期方案改成 Kotlin 侧按会话的句柄表：

- **结构**：`Value::Obj` 改为 `ObjRef{inner: Rc<ObjInner>}`，`ObjInner` 不再持有 `GlobalRef`，而是句柄表的一个槽位（`RefKind::Handle{session, slot}`）。表在 JavaBridge.kt `HandleTable`，按会话一张，1024 个槽位一块，`chunks` 块数组只增不换，所以扩容不改已有槽位的下标，Rust 侧存的 `(session, slot)` 不用刷新。对象数组创建走 `handleChunk` 一次取 n 个槽位。
- **取对象**：`ObjRef::load(env)` → `handleGet(session, slot)`，一次 `CallStaticObjectMethod`，不再有 `NewGlobalRef` / `DeleteGlobalRef`。
- **释放**：`ObjInner` 析构时归还槽位。析构取 env 的方式：`SessionGuard::enter` 时经 `enter_native` 把当前 `JNIEnv*` 记进 thread_local `ENV_PTR`，析构时从这里取；没有 env、或线程上有挂起异常（JNI 不允许带着异常调静态方法）时进 `PENDING_RELEASE` 队列，下一次进入 native 时归还。
- **按底层对象比较**：`same_object`、`lock_monitor`、`register_method_ref` 都先把两侧 `load` 成 `JObject` 再用 `IsSameObject`，不比较槽位号（同一对象可能占两个槽位）。
- **槽位复用**：释放时先清空槽位里的对象，下标再进空闲栈，下次分配直接复用，没有旧对象残留。

真机耗时（Redmi，与 release 等价的 bench 包，改前改后各量两轮）：

| 用例 | 改前（全局引用） | 句柄表 |
|---|---|---|
| `new Object()` 循环 20 万次 | 781 / 755 ms | 760 / 760 ms |
| `list.get(0)` 循环 20 万次 | 438 / 435 ms | 465 / 473 ms |

**耗时持平，没有提速**：每次取对象仍是一次 JNI 调用，只是把 `NewGlobalRef` 换成了 `CallStaticObjectMethod`。这项改动的收益在别处：对象不再占 JNI 全局引用表，循环里创建并逃逸的代理可以回收（见 2.12），不再出现 `global reference table overflow`。

改前的实测留档（debug 包，ART 对可调试应用开启 CheckJNI）：单次 `NewGlobalRef` 约 8.9 µs，`DeleteGlobalRef` 约 0.4 µs，`NewLocalRef` 约 0.16 µs；`new Object()` 循环 20 万次 7150 ms，其中 `new_global_ref` 占 51%；`list.get(0)` 循环 20 万次 5015 ms，占 66%。
**问题**：全局引用增删各是一次 JVM 级操作，且比局部引用贵（要走全局表 + 并发）。`for (Object o : list)` 这种循环会制造 N 个全局引用，再在变量被覆盖时逐个删除。
**建议**（分两步）：
- **短期**：对 `Kind::Str` 以外的小对象不立即建全局引用，而是延后到「值真的离开当前 native 调用」时。`invoke` 返回的局部引用在 `scoped` 帧内有效，只有存进作用域 / 字段 / 数组时才升级为全局引用（`Value::Obj` 改成 `Rc<ObjCell>`，内部 `local` → `global` 懒升级）。需要配合 `nativeSuspend` 把未升级的引用先升级，避免出帧失效。
- **长期**：Kotlin 侧维护按会话的句柄表（`ArrayList<Any?>` + 空闲槽位复用），Rust 持有 `Value::ObjHandle(i64)`。全局引用只在表扩容时出现一次；缺点是对象生命周期到会话结束（与现有 J-8 问题同源），需要配 WeakReference 或分代回收。
**验证**：`dumpsys meminfo` 看全局引用数（`Global refs`），或 ART 的 `-Xjniglobalref` 上限压测。

### 2.4 ★ `Value::Str` 读一次克隆一次
**状态：已完成（2026-12-19）。** `Value::Str` 改为 `Rc<str>`，字面量求值、`stringify`、`+` 拼接等构造处改为 `Rc::from`；`java.rs` 的 `to_java` / `from_java` 同步调整。
真机结果（同一台设备，改前改后各跑 2 次，取稳定值）：读字符串变量 `s.length()` 30 万次 452 → 375 ms，循环里给字符串变量赋值 30 万次 480 → 391 ms，带 3 个 `String` 参数的函数调用 20 万次 830 → 657 ms。自检新增 `perf-str-rc` 6 条，`ROUND2 172/172`，崩溃 0 条。
**位置**：interp.rs `lookup_opt` 返回 `v.clone()`；`Scope::assign` 写一次克隆两次
**问题**：`Value::Str(String)` 是 24 字节 + 堆上 UTF-8。每次读变量、每次传参都重新分配并 memcpy。`for (String s : names) { print(s); }` 每轮至少 3 次字符串堆分配。
**建议**：`Value::Str(Rc<str>)`（或 `Arc<str>`，如果以后要跨线程）。clone 变成引用计数加一。`stringify` / `+` 拼接处构造 `Rc<from>` 即可。
**验证**：改前跑 `int n = 0; String s = "abc"; for (int i = 0; i < 1000000; i++) { n += s.length(); }`，改后对比。

### 2.5 函数调用按参数名重新分配字符串
**状态：已完成（2026-12-19）。** `Param.name` 改为 `Rc<str>`，`Scope` 的 `vars` / `tys` 键改为 `Rc<str>`，`insert_typed` 不再为参数名分配。`TypeRef.raw` 仍是 `String`，带类型的参数每次调用仍会克隆一次类型（1 次分配，改前是 3 次）。
真机结果：`fib(24)` 197 → 176 ms（改前改后各 2 次）；带 3 个 `String` 参数的函数调用 657 → 595 ms。自检同上，全部通过，崩溃 0 条。
**位置**：interp.rs `bind_params` → `insert_typed(p.name.clone(), &p.ty, …)` → `tys.insert(name.clone(), ty.clone())`
**问题**：每次脚本函数调用，每个参数分配 2 个 String（名字 + TypeRef 里的 raw），再算 2 次哈希。递归函数（斐波那契、遍历树）是热点。
**建议**：`Param.name` 改为 `Rc<str>`，`TypeRef.raw` 改为 `Rc<str>`；`Scope` 的 key 用 `Rc<str>`（`HashMap<Rc<str>, …>` 支持 `Borrow<str>` 查找）。这样 `insert_typed` 只是 Rc clone。
**验证**：`int fib(int n) { return n < 2 ? n : fib(n-1) + fib(n-2); } fib(24)` 改前后对比。

### 2.6 ★ 桥接成功路径也 `format!` 上下文
**状态：已完成（2026-12-19）。** `java.rs` 新增 `Ctx`（一段文字、或两三个 `&str` 片段），`call_bridge` / `call_bridge_bool` / `call_bridge_int` 的 `ctx` 参数改为 `impl Into<Ctx>`，只在出错时才拼成完整句子。11 处 `&format!(...)` 全部换成了 `Ctx::Pair` / `Ctx::Quad`，错误文案不变。
真机结果：`ROUND2 166/166`，崩溃 0 条。纯减分配，没有实测耗时。
另外核对发现：Java 方法抛异常时，错误信息用的是异常自己的 `toString()`，不带 `invoke xxx:` 前缀；前缀只在桥接方法找不到、或异常 `toString()` 自身失败时出现。
**位置**：java.rs L1403、1491、1961、1983、2000、2082、2114（`&format!("invoke {method}")` 等）
**问题**：上下文只在 `Err` 分支用到，但每次调用都先构造。
**建议**：`call_bridge` 的 `ctx` 参数改成 `impl FnOnce() -> String`，或传 `(&'static str, &str)` 两个片段按需拼接。改动约 20 行。
**验证**：无需基准，纯减分配。

### 2.7 `find_func` 每次克隆候选 Vec
**状态：已完成（2026-12-19）。** `funcs` 改为 `HashMap<String, Rc<Vec<Rc<FuncDef>>>>`，`find_func` 有多个重载时只克隆一个 `Rc`，不再复制候选表。`define_func` 用 `Rc::make_mut` 写入，表已被调用方共享时才复制一次。没有实测耗时；真机回归 `CASES 40/40`、`ROUND2 198/198`，崩溃 0。
**位置**：interp.rs `find_func`、`define_func`、`Session.funcs`。
**问题**：注释说是为了绕开 `&mut self` 借用，代价是每次调用一个 `Vec` 分配 + N 次 Rc clone。
**建议**：`funcs: HashMap<String, Rc<[Rc<FuncDef>]>>`，clone 一个 Rc 即可；或把 `score_call` 需要的字段拆成独立 struct 以消除借用冲突。

### 2.8 `is_class` 无缓存，静态调用每次探测
**状态：已完成（2026-12-19）。** `interp.rs` 的 `Interpreter::is_class` 把结果（含否定结果）缓存在 `class_exists` 里；`java.rs` 的 `is_class` 先查 JNI 侧的类引用缓存，找不到才跨桥问 Kotlin。真机回归通过，没有实测耗时。
**位置**：java.rs L2137-2150；interp.rs L5370、5227、6698、4507
**问题**：`resolved_names` 缓存了「简单名 → 全名」，但直接调 `java::is_class` 的几处绕过了它，每次 `Foo.bar()` / `Foo.CONST` 都跨 JNI 查一次 Kotlin `classCache`。
**建议**：Rust 侧加 `known_classes: HashMap<String, bool>`，`do_import` 时清空。

### 2.9 `has_static_method` + `call_static` 把实参 `to_java` 两遍
**状态：已完成（2026-12-19 核对，之前已实现）。** `java.rs` 已有 `call_static_if_present`：直接调用，方法不存在时返回 `None`，由调用方回退到实例方法分派；`interp.rs` 里已经没有「先 `has_static_method` 再调用」的写法。本次未改代码。
**位置**：interp.rs L3247-3248（已过时）
**问题**：先判定再调用，两次都走 `args_array`（装箱 + 建数组 + set）。
**建议**：`call_static` 内部在候选不存在时返回一个区分「方法不存在」的错误，外层据此回退到实例方法分派，省掉预判。

### 2.10 `sync_args_back` 对 `Object[]` 全量回读
**位置**：java.rs L1410-1462
**问题**：只要实参里有数组就执行；基本类型数组有「从首个差异处覆盖」的快路径，对象数组每次都 `boxArray` + 逐元素 `from_java`，哪怕 Java 根本没改。`Arrays.sort(arr)` 这种调用后回读是必要的，`Arrays.asList(arr)` 就白做。
**建议**：先解决审查报告 J-1 的分帧问题；性能上可对 `String[]`（元素不可变）只在元素可能被替换时回读——记录调用前 `arr` 的 identity hash 不可行，建议改成「已知会修改的方法名白名单」（`sort`、`fill`、`shuffle`、`swap`、`nextBytes`、`read`）触发回读，其余跳过，并在文档里标注。
**状态：已完成（2026-12-19）。** `sync_args_back` 增加方法名参数和 `MUTATES_OBJECT_ARRAY` 白名单（`sort`、`parallelSort`、`fill`、`shuffle`、`swap`、`reverse`、`arraycopy`、`toArray`）。基本类型数组仍然每次回读；引用类型数组只有方法名在白名单里才回读，`Arrays.asList(arr)` 这类调用不再逐元素 `from_java`。三处调用点都已传入方法名。
**已知限制**：白名单之外、会原地改写引用类型数组的自定义方法（例如自己写的 `static void mySort(String[] a)`）调用后，脚本里的数组仍是旧数据。需要时把方法名加进白名单。
**真机**：`Integer[] o = {3, 1, 2}; Arrays.sort(o);` 回读正确；`CASES 31/31`、`ROUND2 198/198`、回调/销毁/同步各 1/1，崩溃 0。没有单独测耗时。

### 2.11 每次 eval 的 `[timing]` 日志
**状态：已是默认关闭，无需修改（2026-12-19 核对）。** `NativeBsh.timingLog` 默认值是 `false`，`interp.rs` 只在它为真时才输出日志（`java::timing_log_enabled`）。自检里已有 `fix-l5-timing-switch` 覆盖开关两种状态。
**位置**：interp.rs L1336-1345
**问题**：无条件 `Log.e` + 字符串格式化，每次 eval 两次 JNI（`new_string` ×2 + `call_static_method`）。
**建议**：`debuggable` 或脚本开关控制，默认关闭。

### 2.12 闭包求值克隆整条作用域链和 AST
**状态：已完成（2026-12-19）。** 作用域帧此前已是 `Rc<RefCell<ScopeMap>>`，本次只改 AST：`Expr::Lambda.body` 和 `Closure.body` 改为 `Rc<LambdaBody>`，lambda 表达式求值只克隆一个 `Rc`，`clone_body_with_lines`（连同行号表搬运）已删除——函数体地址不变，行号表按原地址直接命中。`Closure.params` 仍是 `Vec<Param>`（每次求值克隆一次）；脚本方法转成闭包（`obj::method`、内部类）时仍会克隆方法体，这两种都发生在创建对象时，不在热点循环里。
真机结果：自检新增 3 条（闭包捕获变量、循环 1 万次创建 `Runnable` 代理、循环 1 万次回调），`ROUND2 181/181`，崩溃 0 条。**没有做改前改后对比，提速未实测。**
**发现一个既有问题（已修，2026-12-19）**：循环里创建的 lambda 如果被转成 Java 代理并注册，闭包会捕获当轮的作用域帧，帧里的代理对象（全局引用）直到整个脚本跑完才释放。修前实测循环 10 万次会报 `global reference table overflow (max=51200)` 崩溃，1 万次正常。

**修法：Rust 侧引用计数释放，不靠 GC。** `Value::Obj` 改为包装类型 `ObjRef`（当时内含 jni `GlobalRef`，现为由 `Rc` 共享的句柄表槽位，见 2.3），lambda 代理额外带一个 `ProxyHook`。代理的最后一个 Rust `Value` 释放时，钩子把 `Session.lambdas` 里对应的闭包移除（先 remove 出表再丢，重入时排队，只在会话的脚本线程上生效；会话销毁前先清掉线程登记让钩子空操作）。

- **已逃逸代理的弱化与回收（2026-12-19）**：交给 Java 的代理不再一律保留到会话结束。帧结束时，若闭包已逃逸（在 `pinned_lambdas` 里）且帧里的代理没有被帧外的 Rust 变量持有（`!proxy_held_outside`），就把句柄表里这个槽位从强持有改成 `WeakReference`（`handleWeaken`）。Java 侧不再引用代理后（例如 `list.clear()` 再 GC），槽位被清空；eval 结束时 `collect_weak_lambdas` 向 Kotlin 取已清槽位列表（`handleCollectWeak`），把对应闭包移出表，闭包保住的帧随之释放，槽位归还空闲栈。
  - 释放条件：代理所在的帧只被这个闭包自己持有，且帧里的代理引用计数为 1。否则帧还会留着，闭包留在表里。
  - 回调时读到已弱化的变量：Java 还持有就取弱引用；已清空则按 lambda id 用表里的闭包重建代理（`make_proxy_raw`）并改回强持有，不返回 null。
  - 槽位复用安全：已清的弱化槽位不立即复用，等 Rust 归还后才进空闲栈，旧代理不会被重建到别的对象上。
- **自环处理**：`Runnable r = () -> {}` 写在循环体帧里时，闭包捕获的正是这一帧，帧又持有 `r` 的代理，引用计数永远到不了零。`pop_scope` 在帧结束时检查：若持有这一帧的闭包恰好就是帧里存着代理的那些，并且它们在帧结束后都不会再被执行（没有逃逸，代理和裸闭包在帧外都没有持有者），才把绑定清掉；只要有一个还会活着，整帧都保留。因此 `keep = r` 后覆盖 `r`、被别的闭包经帧持有、传给 Java 后再回调的代理都仍然可用。
  - 第一版只看「持有帧的闭包是否都是帧里的代理」，漏掉了闭包本身还活着的情况：`a = () -> { r.run(); }` 把 `a` 传给 Java 或存进外层变量后，帧结束时 `r` 被清成 null，回调报 `NullPointerException`。已按上面的规则修正，并加了 `lambda-lp6` / `lambda-lp7` 两条回归用例。
  - 保守取舍：帧里若还有裸 lambda（`Object o = () -> {}`）捕获同一帧，同帧里的代理不会释放，属于多留不漏删。
- **局限**：逃逸代理的回收时机取决于 Java GC，GC 没跑之前仍占槽位；不再受 JNI 全局引用表上限约束。
- 两类代理各靠一边回收：没逃逸的靠 Rust 引用计数；逃逸的靠 Kotlin `WeakReference` 加 Rust 侧释放闭包两步完成。只用 `WeakReference` 时跨 JNI 引用环一个都收不了，只用引用计数时代理被 Java 持有时闭包永远留着。

真机结果（Redmi，Android 16）：自检新增 `lambda-lp1-60k-in-loop`（循环 6 万次创建 `Runnable` 代理，不交给 Java 的随帧释放，只执行最后一个，输出 `loop-done:60000:1`）、`lambda-lp2-escaped-to-java`（传给 Java 后清掉脚本变量，跨 eval 回调）、`lambda-lp3-keep-alias`（`keep = r` 后覆盖 `r`）、`lambda-lp4-captured-by-closure` / `lambda-lp5-captured-after-overwrite`（被另一个闭包持有、外层变量覆盖后仍可用）、`lambda-lp6-escaped-reads-sibling` / `lambda-lp7-outer-alias-reads-sibling`（读同帧兄弟变量的闭包逃逸后仍可用）、`lambda-lp8-60k-escaped-in-loop`（循环里 `for (int i=0;i<60000;i++){Runnable r=()->{hits++;}; list.add(r);}`，6 万个全部逃逸，执行最后一个）、`lambda-lp9-rebuild-after-gc`（逃逸代理被 GC 回收后回调，按 lambda id 重建）、`lambda-lp10-held-by-java-after-gc`（Java 仍持有的 100 个代理 GC 后照常回调）。
内部状态核对（临时日志，已删除）：lp8 执行完 6 万个代理全部弱化、一个未收；清空 list 并 GC 后收回 60000 个，下一轮 eval 时空闲栈为 60000，说明 Rust 侧闭包和帧确实释放。
最终 `CASES 43/43`、`ROUND2 202/202`、`DESTROY 1/1`，崩溃 0 条。弱化版本的耗时（bench 包）：`new Object()` 循环 20 万次 840 / 775 ms，`list.get(0)` 循环 20 万次 454 / 447 ms，与 2.3 的两组数据在同一个范围内。
**问题**：每次对 lambda 表达式求值都克隆 AST 和所有作用域。审查报告 I-1 / I-7 已从正确性角度指出；性能上，在循环里创建回调的脚本每轮都付这笔开销。
**建议**：与 I-1 的修法一致——作用域改 `Rc<RefCell<ScopeMap>>`，AST 用 `Rc<LambdaBody>`。

### 2.13 其他小项
**状态（2026-12-19）：** 以下各项已完成，真机回归通过，均未实测耗时：
- 类栈和静态导入为空时不再克隆；`script_class_name` 在名字不含点号时不再分配。
- `typecheck.rs` 的类名查找加了名字级缓存。
- `parser.rs` 的 `try_parse_lambda` 改用配对表，不再是 O(n²)。
- `lexer.rs` 不再为运算符拼临时字符串。

原始记录：

- `class_stack.clone()`（5500）、`static_imports.clone()`（5548 / 4480）：每次调用克隆一个 Vec。
- `script_class_name`（1484-1543）每次分配多个 String 并全表扫描 `classes`，`ensure_class` 每次静态调用都进。
- typecheck.rs `is_known_class`（267-290）无 name 级缓存，每个 `Foo.bar()` 调用点重跑 wildcard 循环。
- parser.rs `try_parse_lambda` 对嵌套括号 O(n²)（607-625），只影响解析阶段。
- lexer.rs 每个运算符构造 3 个临时 String（484、496、512）。

---

## 3. 架构级选项（收益大，改动大）

### 3.1 热调用点用 `MethodHandle` 替代 `Method.invoke`
**状态：实测无收益，已撤回，代码保持 `Method.invoke`（2026-12-19）。** 在 `Candidate` 上缓存 `unreflect` 得到的 `MethodHandle`，`call` 改用 `invokeWithArguments`，真机结果：`Objects.isNull` 静态调用 9 万次从 1346 ms 变成 3136 ms（慢 2.3 倍，`invokeWithArguments` 每次都要按 `Object` 签名做适配），并且可变参数方法的实参被重复展开、结果出错。要拿到收益只能为固定签名生成 `invokeExact` 适配器，而 Android 没有 `LambdaMetafactory`，需要手写每种签名的适配器，暂不做。
Kotlin 侧 `findMethod` 已有 `lastHit` 快路径，但最终仍是 `Method.invoke`：每次要装箱可变参数、做访问检查。对命中的调用点，可以按 `(Class, name, argc)` 缓存一个 `MethodHandle`，用 `invokeWithArguments`（仍装箱）或为常见签名生成 `invokeExact` 适配器（不装箱，ART 能内联）。预期 Java 调用再快 2–3 倍，但要处理接收者为 null、异常解包（`InvocationTargetException` 变成 `Throwable` 直接抛）。

### 3.2 把高频 Java 类做成 Rust 内联
**状态：已完成（2026-12-19）。** `Math.*`、`System.currentTimeMillis`、`Integer.parseInt`、`String` 常用方法原本已内联。本轮在 `java.rs` 新增 `fast_instance` / `FastIds`：启动后一次性取好 `JMethodID`（`OnceLock` 缓存），以下调用直接 `call_method_unchecked`，不再经过 `JavaBridge.invoke`（建字符串、建实参数组、解析类、匹配重载、`Method.invoke`）：

- `StringBuilder.append(x)`：按实参类型选 `String/int/long/char/boolean/double/float/Object` 重载；返回 `this` 时直接复用原值，不建新全局引用。
- `StringBuilder.toString()`；`new StringBuilder()` / `new StringBuilder("s")` 走缓存的构造器 ID。
- `List.size()` / `isEmpty()` / `get(i)` / `add(x)`：方法 ID 取自 `java.util.List` 接口，调用时按实例真实类型虚分派；`get` 返回值若是 `String` 直接取，其余仍交给 `from_java`（分类标签由 Kotlin 给出）。
- `Integer.valueOf(int)` / `Long.valueOf(long)`：用缓存的 `valueOf` 装箱，回脚本时按原规则拆成基本类型。

实参形态不在上述范围内（`append(char[])`、`append(null)`、`list.get(long)`、`remove/set` 等）时返回 `None`，原样交给反射路径，报错文案和 `catch` 绑定异常的行为不变（Java 抛异常时同样经 `take_exception` 保留异常对象）。

**真机结果**（自检 `perf-fast32` 8 项全过）：`list.get(0)` 30 万次 2510 → 约 920 ms；`sb.append("x")` + `setLength(0)` 3 万次约 270 ms、`clear()` + 2 次 `add` 3 万次约 290 ms（这两项没有改前基线）。`CASES 31/31`、`ROUND2` 无失败、无崩溃。

**核对时发现的既有问题（2026-12-19 复核）**：
- `sb.append(null)` 报「null cannot be converted to the primitive type char」——属实，已修。出错的是静态检查用的重载打分 `JavaBridge.kt` `scoreArgType`：实参类型为空（null 或未知）时所有形参一律 0 分，`append(char)` 与 `append(String)` 并列后取第一个。现在空实参对基本类型形参记 -1 分，排在引用形参之后；不直接排除，没有别的候选时仍由后续赋值检查报错。
  - 注意这与 Java 并不相同：javac 对 `sb.append(null)` 报二义（`append(CharSequence)` 与 `append(char[])` 都匹配），拒绝编译；脚本引擎的取舍是选引用类型形参、并列时取第一个，输出 `null`。
  - 已知边界（未改）：打分是各实参得分相加，-1 分可能被其余实参盖过。例如重载 `m(int, String)` 与 `m(Object, CharSequence)`，调用 `m(null, "s")` 时前者 5 分、后者 4 分，会选中前者并报 null 转不了 int（Java 选后者）。JDK 里没找到这种形状的重载，暂不处理；要彻底解决需改成「先筛可适用、再打分」。
- `list.remove(1)`「匹配到 `remove(Object)`，返回被移除的元素而不是 boolean」——这条是误判，不改。运行时选中的就是 `remove(int)`（真机日志核对过），它在 Java 里返回的本来是被移除的元素（`E`），`remove(Object)` 才返回 boolean。新增自检按 Java 语义验证：`List<String>` 下 `String s = list.remove(1)` 得到元素，`boolean b = list.remove("a")` 得到 boolean。

自检：`overload-ol1-append-null`、`overload-ol2-remove-int`，真机 `CASES 40/40`，崩溃 0。

### 3.3 脚本函数调用缓存作用域模板
`exec_func` 每次新建 `ScopeMap` 并逐参数 insert。可以在 `FuncDef` 上预存一份「参数名 → 槽位」的 `Vec<(Rc<str>, TypeRef)>`，调用时按槽位直接写 `Vec<Value>`，作用域改成「固定槽位 + 哈希表溢出区」的两级结构。递归热点函数收益明显。
**状态：已完成（2026-12-19）。** `interp.rs` 的 `Scope` 改成两级结构：前 6 个变量放在线性 `slots` 里按名字查找，超过后进入 `vars` / `tys` 哈希表；`Slot` 直接持有 `Rc<str>`、`Value` 和声明类型，不再每次调用克隆类型字符串。`Param.ty` 改为 `Rc<TypeRef>`，`bind_params` 用 `insert_typed_rc` 直接共享形参类型。没有做「按槽位索引直接写」的 AST 改造。
**真机**（同一台设备，前后各一轮，波动约 ±8%）：`fib(24)` 175 → 154 ms；3 个 `String` 参数的脚本函数调用 593 → 547 ms；字符串读变量 381 → 408 ms（在波动范围内）。`CASES 31/31`、`ROUND2 198/198`、回调/销毁/同步各 1/1，崩溃 0。

---

## 4. 怎么验证

| 项目 | 方法 |
|---|---|
| JNI 往返次数 | 在 `call_bridge` / `call_bridge_int` / `box_prim` 加 `AtomicU64` 计数，eval 结束时输出 |
| 堆分配 | Rust 侧用自定义 `GlobalAlloc` 计数；Kotlin 侧用 `Debug.startMethodTracing` 或 allocation tracker |
| 全局引用 | `dumpsys meminfo <pid>` 的 `Global refs`；或 `adb shell kill -10 <pid>` 触发 ANR 转储看 `JNI: Global references` |
| 脚本基准 | ① 纯脚本空循环 ② `fib(24)` ③ `list.get(i)` 百万次 ④ 字符串拼接百万次 ⑤ `sb.append` 链；改前后各跑 5 次取中位数 |

耗时用例已经在自检 `SubclassProbe.kt` 里：`perf-loop`、`perf-static`、`perf-bridge-static`、`perf-scriptcall`、`perf-instanceof`、`perf-catch`、`perf-methodref`、`perf-ht-new`、`perf-ht-get`，随 `SUBCLASS_PROBE` 广播一起跑，输出里直接是毫秒数。`assets/samples/` 里只有示例脚本，没有基准脚本。

**量耗时要用 bench 包**（`./gradlew assembleBench`，与 release 等价，不混淆）。debug 包受 Kotlin 调试构建影响，同样的脚本明显偏慢：`perf-ht-new` 在 debug 包约 1900 ms，在 bench 包约 760–840 ms。
