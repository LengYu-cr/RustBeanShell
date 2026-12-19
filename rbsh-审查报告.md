# rbsh 引擎代码审查报告

审查对象：`/sdcard/下载/rust-bsh/native/rbsh/src/`（7 个文件，约 17k 行 Rust）
参考：`app/.../engine/*.kt`（Kotlin 桥接层）
审查日期：2026-12-18

分级：🔴 Bug（错误结果 / 崩溃） · 🟡 隐患（特定条件出错 / 维护风险） · 🔵 优化

---

## 0. 总览

| 文件 | 🔴 | 🟡 | 🔵 | 备注 |
|---|---|---|---|---|
| interp.rs | 5 | 7 | 1 | 主体逻辑，问题最集中 |
| typecheck.rs | 2 | 1 | 1 | 存在对合法代码的误报 |
| parser / lexer / ast | 6 | 7 | 1 | 字面量与边角语法 |
| java.rs | 3 | 7 | 1 | JNI 细节，签名全部正确 |
| lib.rs / NativeBsh.kt | 1 | 3 | 2 | JNI 边界与生命周期 |
| **合计** | **17** | **25** | **6** | |

修复优先级建议：
1. **会崩溃 / 丢数据（★）**：L-1（销毁后 use-after-free）、J-1（局部引用溢出 abort）、P-6（深嵌套栈溢出）、I-4（异常对象丢失）。
2. **结果静默出错**：I-1（闭包写不回）、I-2（下标双求值）、I-3（字符串长度）、P-4（八进制转义）、I-8（复合赋值类型）、J-2（多维数组回传）。
3. **合法代码被拒绝**：T-2、P-1、P-2、P-3、P-5、I-5。
4. **内存增长**：I-7、J-8、P-12。
5. 性能项最后处理。

---

## 1. interp.rs（解释器核心）

### 🔴 I-1 ★ 闭包按值捕获，对外部变量的修改只落在私有副本上
**位置**：interp.rs:4937-4953（Lambda 创建）、3019-3058（call_closure）
**代码**：
```rust
captured: self.scopes.iter()
    .map(|s| Rc::new(RefCell::new(s.clone())))   // 整份克隆
    .collect();
...
// 调用结束
orig.borrow_mut().writeback_from(live);           // 写回的是闭包私有克隆，不是活作用域
```
**触发**：
```java
int n = 1; inc = () -> n = n + 1; inc(); inc(); print(n);   // 输出 1，Java 为 3
int x = 1; f = () -> x; x = 2; print(f());                  // 输出 1，Java 为 2
```
**影响**：所有「闭包修改外部计数器 / 累加器」的写法都静默失效，且每次求值 lambda 都整份克隆作用域链。
**建议**：作用域栈改为 `Vec<Rc<RefCell<ScopeMap>>>`，闭包直接持有 Rc，删掉克隆与 writeback；顺带解决 🟡 I-7 的内存增长。
> ✅ **已修复**（2026-12-19）。按建议改造：作用域栈（含挂起/恢复的 `ThreadFrames`）改为 `Vec<Rc<RefCell<ScopeMap>>>`，闭包的 `captured` 直接持有栈上同一批 `Rc`，调用时把捕获帧接到 `scopes[0]` 之上执行；删除了整份克隆和 `writeback_from`。闭包对被捕获变量的读写直接作用在创建它的作用域上，创建闭包时的克隆成本一并消除（I-7 剩余部分）。
>
> **需知**：
> - 闭包现在按引用共享作用域：循环里创建的闭包读到的是循环变量**当前**的值（与 Java 捕获快照不同，与 bsh 一致）。
> - 闭包体内新声明的变量仍落在闭包自己的参数帧里，调用结束即丢弃，不外泄。
> - 测试时发现的既有限制（未修改）：`o(1)` 这种直接调用变量的写法解析器不支持；lambda 直接作为函数式接口类型的实参传入时不会转成代理，需先赋给带类型的变量。
>
> **真机验证**：
> - `int n = 1; inc = () -> n = n + 1; inc(); inc(); print(n);` 输出 `3`（修复前为 1）。
> - `int x = 1; f = () -> x; x = 2; print(f());` 输出 `2`（修复前为 1）。
> - 闭包作为参数传入函数后修改外部变量：输出 `4,3`，累加结果对外可见。
> - `Runnable r = () -> n = n + 1;` 经 Java 代理调用两次后 `n` 为 3。
> - 循环内创建的闭包读到循环变量当前值：循环结束后输出 `2`。
> - 既有 `fix-d1-sync-ui`（`uiHelper.post` 回调）与 I-7 的循环创建 20000 个 lambda 用例均通过；全量回归 `CASES 31/31`、`ROUND2 59/59`、`CALLBACK`、`DESTROY` 全绿。

### 🔴 I-2 ★ `++` / `--` / `+=` 对下标和成员目标求值两次
**位置**：interp.rs:4886（`IncDec` 先 `eval(target)`）、4905（再 `assign` → `pre_eval_lvalue` 重新求 base / 下标）；4619-4622（`OpAssign` 成员分支同样）
**触发**：
```java
int[] a = {0,0,0}; int i = 0; a[i++]++;     // 写到 a[1]，i 变 2；Java 写 a[0]，i 变 1
obj().count += 1;                            // obj() 被调用两次
```
**建议**：先 `pre_eval_lvalue` 得到 `LvalParts`，读、算、写都基于同一份 base / 下标。
> ✅ **已修复**（2026-12-19）。`IncDec` 与 `OpAssign` 都改为：先 `pre_eval_lvalue` 求出 base 与下标，用 `read_lvalue`（下标走 `read_index`，成员走新拆出的 `member_of`）读取当前值，再 `assign_with` 写回同一份 base / 下标。`Foo.bar += 1` 这类静态访问没有运行时子表达式，仍按原路径处理。
>
> **真机验证**：
> - `int[] a = {0,0,0}; int i = 0; a[i++]++;` 输出 `1,0,1`（写到 a[0]，i 变 1）。
> - `int r = a[i++]--;` 输出 `5,4,0,1`。
> - `get().count += 1;` 中 `get()` 只调用一次（`c.count` 为 1，调用计数为 1）。
> - `c.count++; ++c.count;` 输出 `2`；`D.s += 2; D.s++;` 输出 `4`。

### 🔴 I-3 ★ 字符串按 Unicode 码点而不是 UTF-16 处理
**位置**：interp.rs:5241、7092（`.length` ）、7098-7106（`charAt`，`chars[i] as u16` 截断）、6514-6522（`s[i]`）
**触发**：
```java
String s = "😀";
print(s.length());      // 1，Java 为 2
print(s.charAt(0));     // 得到 U+83F0（截断后的代理对低位），Java 为 U+D83D
```
**影响**：所有涉及 emoji / 生僻字的索引、截断、长度都与 Java 不一致；传回 Java API 时会产生乱码。
**建议**：统一用 `s.encode_utf16()` 处理长度、下标和 `charAt`。
> ✅ **已修复**（2026-12-19）。`length`（属性与方法两种写法）、`s[i]`、`charAt`、`toCharArray`、`substring`、`indexOf`、`lastIndexOf` 全部改为按 UTF-16 码元计算，与 Java 一致。
>
> **需知**：
> - `charAt` / `s[i]` 取到代理项时得到的是对应的 `char` 码元；把它拼进字符串或打印时输出为 `\uD83D` 这样的转义文本（Rust 字符串存不下孤立代理项，沿用既有约定）。
> - `substring` 的截断位置落在代理对中间时，无法表示的那半个字符变成 U+FFFD。
> - `split`、`replaceAll` 等本来就交给 Java 处理的方法不受影响。
>
> **真机验证**：
> - `"😀x".length()` 为 3，`charAt(0)`、`charAt(1)` 为两个代理项，`charAt(2)` 为 `x`。
> - `"a😀b"[1]` 为高位代理，`substring(0, 1)` 为 `a`，`substring(0, 3)` 为 `a😀`，`indexOf("b")` 为 3。
> - `toCharArray()` 长度为 2，首元素与 `charAt(0)` 相等。
> - `"😀".charAt(2)` 抛 `StringIndexOutOfBoundsException`。

### 🔴 I-4 Java 异常穿过「没有匹配 catch 的 try」后原对象丢失
**位置**：interp.rs:4157（`take_throwable()` 取出后只有 catch 命中才使用）、849-860（`synth_throwable` 按消息重建）
**触发**：
```java
try { try { throw new IOException("x"); } catch (NumberFormatException e) {} }
catch (IOException e) { print(e.getMessage()); }
```
内层不命中，外层拿到的不是原 `IOException`，而是按消息新建的对象；没有 `(String)` 枘造器的自定义异常会退化成 `RuntimeException`，外层 `catch (IOException e)` 不匹配。
**建议**：`Err` 变体携带 `GlobalRef`原始对象向外传；或未命中时把 throwable 放回 `LAST_THROWABLE`。
> ✅ **已修复**（2026-12-18）。采用后者：`exec_try` 记录是否有 catch 命中，未命中时把异常实体原样放回 `LAST_THROWABLE`（脚本 `throw` 字符串等无实体的情况则清空），外层 try / 调用方拿到的仍是原始对象。
>
> **真机验证**：`try { try { new FileInputStream("/no/such/f"); } catch (NumberFormatException e) {} } catch (IOException e) {...}`，外层 catch 命中，`e instanceof IOException` 为 true，`getMessage()` 保留原始消息。脚本类继承 Java 异常的场景无法测试（引擎不允许脚本类继承 Java 类）。

### 🔴 I-5 脚本内 `eval()` 会清掉外层的 package / source_path / loaded
**位置**：interp.rs:3527-3534（`eval_source` → `run` → `run_file`）、5860-5871（`interpreter.source()`）
**说明**：`run_file` 无条件重置 `package = None`、`loaded.clear()`（见 1300- 1306）。在带 `package a.b;` 的脚本里调用 `this.eval("1+1")` 之后，`new Helper()` 这类按需加载同包类的操作会因为 `package` 变成 None 而找不到类。
**建议**：`run_file` 进入时保存这些字段、退出时恢复，只在最外层（没有正在运行的脚本时）清空。
> ✅ **已修复**（2026-12-18）。`Session` 增加 `run_depth`；`run_file` 拆成包装层和 `run_file_inner`，重入（`run_depth > 0`）时保存 `package` / `source_path` / `loaded` / `loading` 并在退出时还原，最外层行为不变。
>
> **真机验证（不完整）**：只验证了嵌套 `this.eval(...)` 后外层作用域与后续执行正常（`int a = 1; this.eval("int z = 9;"); print(a + 1);` 输出 `2`）。报告描述的「带 `package` 的脚本 eval 后按需加载同包类」需要脚本文件目录，真机未复现，引擎也没有暴露读取当前 `package` 的接口。
>
> **排查记录（非缺陷）**：曾怀疑 `eval("...")` 出现在表达式位置时解析失败。实际原因是传入的源码末尾没有分号：`this.eval("1")`、`this.eval("1 + 1")` 报 `expected Semi, found Eof`，`this.eval("1 + 1;")` 与 `int r = this.eval("40 + 2;"); print(r);` 均正常。语句必须以分号结尾，与 Java 一致，无需修改。

### 🟡 I-6 顶层函数能读到调用方的局部变量
**位置**：interp.rs:2771-2794（`exec_func`）、2743-2769（`exec_static_method`）：只 `scopes.push`，不压 `scope_floors`、不替换 `this_stack`
**触发**：
```java
int m() { int secret = 42; return f(); }
int f() { return secret; }      // 返回 42，Java 编译不过
```
静态方法里 `this` 也会指向调用方实例。
**建议**：与 `exec_ctor` / 实例方法一致，压 `scope_floors` 并替换 `this_stack` / `class_stack`。
> ✅ **已修复**（2026-12-19）。`exec_func` 与 `exec_static_method` 现在都压 `scope_floors`，并把 `this` 换成全局脚本实例。只压 `scope_floors` 不够：变量查找和赋值会把 floor 之前的所有作用域当作外层变量，而调用方的局部变量正好在其中，所以另加 `global_floor`（脚本顶层作用域数量），回查外层时最多到这里，调用方函数帧里的作用域不可见、不可写。
>
> **真机验证**：
> - `int f() { return secret; } int m() { int secret = 42; return f(); }`：`f()` 抛异常，外层变量未被改写。
> - `int f() { n = 9; return n; } int m() { int n = 1; f(); return n; }`：`m()` 仍返回 `1`。
> - 静态方法 `C.s()` 读调用方局部变量：同样抛异常。
> - 顶层函数读写全局变量仍正常（`g = 5; f()` 内 `g + 1`，输出 `6` / `6`）。

### 🟡 I-7 lambda 注册表与作用域克隆无上限增长
**位置**：interp.rs:4937-4953、3159-3178、4782-4795
**说明**：每次对 lambda 表达式求值都注册一个新 id 并整份克隆所有作用域，直到 Session 销毁才释放。循环里创建回调的脚本内存会持续上涨。
**建议**：延迟到真正传给 Java（`proxy_for`）时再注册；I-1 的 Rc 改造也会消除克隆。
> ✅ **已修复（注册表部分）**（2026-12-19）。lambda 求值时不再登记，只在真正交给 Java 时登记：
> - 转成函数式接口（`proxy_for`）时登记。
> - 以 id 标记（`LambdaHandle`）形式传入 Java 时，由 `to_java` 直接登记进会话的 lambda 表。为此 eval 入口用 `set_current_session` 在脚本线程上登记当前会话指针，守卫离开即清除。这条路径必须同步登记：`uiHelper.post(() -> ...)` 是阻塞调用，回调发生在主线程，闭包是 `Rc` 不能跨线程交接，用线程本地队列会回调失败（真机复现过 `lambda is no longer valid`）。
> - 从未传出的闭包随 Value 释放，不再堆积。创建闭包时的作用域克隆成本已随 I-1 的 Rc 改造消除（2026-12-19）。
>
> **真机验证**：`Supplier s = () -> 7; s.get()` 输出 `7`；lambda 放进 `Object[]`、`List` 后取出再调用，分别输出 `7`、`8`；循环创建 20000 个捕获循环变量的 lambda 正常结束；既有 `fix-d1-sync-ui`（`uiHelper.post` 回调）通过。注册表不再增长这一点没有直接测量内存，依据是代码路径。

### 🟡 I-8 `int x = 1; x += 0.5;` 之后 x 变成 double
**位置**：interp.rs:4616-4622；`coerce_decl` 924-928 只收口 Long / Char；三目 4674-4680 同理
**说明**：Java 的 `x += 0.5` 等价于 `x = (int)(x + 0.5)`。这里 x 变成 1.5，后续作为 `int` 实参的重载分派会选错。
**建议**：复合赋值和三目结果按声明类型收口。
> ✅ **已修复**（2026-12-19）。新增 `narrow_numeric`（按 Java 的转换规则截断：浮点向零取整、超范围饱和、NaN 为 0；整数按目标宽度回绕），用于两处：
> - 复合赋值的目标是**局部/全局变量**时，结果按变量声明类型收口后再写入。
> - 声明的初始化表达式是三目时，结果按声明类型收口（三目两个分支会做数值提升）。
>
> **未做**：目标是数组元素或字段时（`a[0] += 0.5`、`c.count += 0.5`）仍不收口，因为这两类目标没有统一的声明类型来源。普通赋值 `int x = 1; x = 1.5;` 行为未变（仍是 1.5，javac 会拒绝该写法）。
>
> **真机验证**：
> - `int x = 1; x += 0.5;` 输出 `1`，重载分派选中 `int` 版本（修复前为 1.5 并选中 `double`）。
> - `long x = 1; x += 1e20;` 输出 `Long.MAX_VALUE`；`short s = 100; s += 40000.9;` 得 `-25436`；`byte b = 1; b *= 300;` 得 `44`；`char c = 'a'; c += 2;` 得 `c`。
> - `double d = 1; d += 0.5;` 仍为 `1.5`。
> - `int x = f ? 1 : 2.0;` 输出 `2`，分派选中 `int` 版本。
> - 全量回归 `CASES 31/31`、`ROUND2 64/64`、`CALLBACK`、`DESTROY` 全绿。

### 🟡 I-9 未初始化的基本类型局部变量是 null
**位置**：interp.rs:3682-3686
**说明**：`int x; print(x + 1);` 报「does not support null and int」，Java 编译期就报「might not have been initialized」。应给 `field_default` 同样的默认值，或报一条更准确的错误。
> ✅ **已修复**（2026-12-19）。两条路径现在都对齐 Java：
> - 直接读取未初始化变量：类型检查先于运行期拒绝，报 `variable x might not have been initialized (in top-level statement 2)`（带 T-1 加的位置信息），与 javac 的报错含义一致。
> - 类型检查放行、但运行时实际未赋值的情况（如 T-2 提到的「先 `break` 后赋值」）：变量声明时按声明类型写入默认值（复用 `field_default`），不再留下 null 参与运算。
>
> **真机验证**：
> - `int x; print(x + 1);` 报 `might not have been initialized`，不再出现 `does not support null and int`。
> - `int x; while (true) { if (true) { break; } x = 5; }` 之后输出 `0`；`long` 同样为 `0`。
> - `String s;` 在同样的循环结构之后仍为 `null`（引用类型默认值不变）。
> - 全量回归 `CASES 31/31`、`ROUND2 67/67`、`CALLBACK`、`DESTROY` 全绿。

### 🟡 I-10 `eval()` / `source()` 递归不受 `MAX_DEPTH` 保护
**位置**：interp.rs:3527-3534、5860-5871
**说明**：脚本 `source("self.java")` 递归调用自身会一路走原生栈直到 SIGSEGV，`catch_unwind` 拦不住。建议 `run_file` 入口 `self.enter()?`。
> ✅ **已修复**（2026-12-19）。没有采用 `enter()`：真机验证时发现通用的 `MAX_DEPTH`（500）拦不住——每层 `source` 都要经过解析、类型检查和执行，原生栈开销远大于函数调用，不到 500 层就溢出崩溃。改为在 `run_file` 入口增加 `MAX_SOURCE_DEPTH = 64`，嵌套 `eval` / `source` 超过 64 层返回 `java.lang.StackOverflowError: nested eval/source depth exceeded`。检查放在保存/还原脚本状态之前，提前返回不会漏还原。
>
> **需知**：超过 64 层的正常嵌套 `eval` / `source` 也会被拒绝，这个上限比通用的 500 层调用深度小得多。
>
> **真机验证**：
> - `this.interpreter.source("<自引用脚本>")`（文件内容是再次 source 自己）返回 `StackOverflowError`，后续语句不再执行，进程存活；修复前原生栈溢出，应用直接崩溃。
> - `this.interpreter.source("<普通脚本>"); print(leafV + 1);` 输出 `42`，被加载文件声明的顶层变量对调用方可见。
> - `this.eval(...)` 的嵌套路径走同一个入口，受同样限制；递归 `eval` 未单独实测。
> - 全量回归 `CASES 31/31`、`ROUND2 69/69`、`CALLBACK`、`DESTROY` 全绿。

### 🟡 I-11 `synchronized` 块内让出闸门可能死锁
**位置**：interp.rs:3824-3867；配合 JavaBridge.kt:1145 的阻塞调用让闸
**说明**：线程 A 在持有 Java 监视器期间阻塞调用并让出闸门，线程 B 拿到闸门后在 `monitor enter` 上卡住，A 醒来后 `reacquireGate` 永远等不到闸门。
**建议**：`synchronized` 块期间禁止 `releaseGate`，或在文档中明确标注。

> ✅ **已修复**（2026-12-19）
> **做法与建议不同**：没有采用「块期间禁止让出闸门」——既有用例 `fix-d1-sync-ui` 专门支持在 `synchronized` 块内调 `ui()`，主线程回调需要进入会话，禁止让出会让它死锁。改为 `java::enter_monitor`（java.rs）：进入监视器前先 `releaseGate()` 让出闸门 → `MonitorEnter` 等锁 → `reacquireGate()` 取回；`MonitorEnter/Exit` 仍由同一线程配对（JNI 要求），`exec_synchronized`（interp.rs）仅换用该入口。
> **顺带修的隐患**：挂起帧原先只按会话查找取回，同一会话两个线程同时挂起（一个 `sleep`、一个等监视器）时先醒的会接走对方的帧。`ThreadFrames` 增加线程标识，`nativeResume` 按「会话 + 线程」取回（interp.rs、lib.rs）。
> **排查记录**：首版用 `call_static_method` 调 `releaseGate`，但 `NativeBsh` 是 Kotlin `object`、方法是实例方法，调用失败后走回退分支（握着闸门进监视器），表象仍是死锁；改为取 `INSTANCE` 后走实例调用。
> **真机验证**（Redmi, debug 自检广播）：新增 `fix-i11-sync-deadlock`（A 持锁块内 `Thread.sleep(1500)`，600ms 后 B 进同一把锁，判定两线程返回码 0 且 `A-done` 在 `B-got` 前）→ `SYNC PASS (1/1)`；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`ROUND2 69/69`，进程存活。
> **未做/需知**：
> - 块内回调再次进入同一把监视器（`ui()` 里又碰同一个锁对象）只能靠宿主 10 秒超时兜底，未实测。
> - 只覆盖 Java 对象锁分支；脚本对象锁分支（`lock_for`）未改，本轮未验证其是否有同类问题。
> - `releaseGate` 失败（`nativeSuspend` 摘帧失败）时仍按原样握着闸门进监视器，即退回修复前行为。

### 🟡 I-12 其他与 Java 不一致的语义
- `(int) 1e20` 得 -1（6966-6983，饱和后截断），Java 为 `Integer.MAX_VALUE`。
- `true & false` 报错（6812，`int_operand` 不接受 Bool）。
- `equalsIgnoreCase` 只比较 ASCII（7193-7196）；`compareTo` 只返回 -1/0/1（7197-7204）；`trim` 用 Unicode 空白（7097）。
- 实例上调静态方法报 not found（5737-5742）；非枚举脚本对象 `compareTo` 静默返回 0（5815-5834）。

> ✅ **已修复**（2026-12-19）六项全部处理，均在 interp.rs：
> - **浮点强转**：`(int)/(short)/(byte)` 对浮点先按 32 位饱和再截断，`(int) 1e20` 得 `2147483647`，`(byte) 1e20` 得 `-1`（与 Java 一致）。
> - **布尔位运算**：`&`、`|`、`^` 两侧均为布尔时按 Java 的不短路逻辑运算，两侧都会求值；`&&`/`||` 行为不变。
> - **`equalsIgnoreCase`**：按 JDK 算法逐字符「先小写再大写」比较，支持非 ASCII 字母；映射后不止一个字符的保持原字符（所以 `"STRASSE"` 与 `"straße"` 在 Java 里也不相等）。
> - **`compareTo`（字符串）**：返回首个不同位置的 UTF-16 码元之差，无不同位置时返回长度差，不再是固定的 -1/0/1。
> - **`trim` / `strip`**：`trim` 只去掉不大于 U+0020 的字符（不再去掉全角空格、NBSP），Unicode 空白交给 `strip`。
> - **实例上调静态方法**：脚本对象上未命中实例方法时，再按对象的类查静态方法。
> - **`compareTo` 缺失**：非枚举脚本对象没有 `compareTo` 时报错，不再静默返回 0；类里自己定义了 `compareTo` 的照常调用。
>
> **真机验证**（debug 自检广播）：新增 8 个用例 `fix-i12-*`（整数强转、布尔位运算、`equalsIgnoreCase`、字符串 `compareTo`、`trim`/`strip`、实例调静态方法、`compareTo` 缺失报错、自定义 `compareTo`）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 77/77`，进程存活。
>
> **未做/需知**：
> - 期望值是按 Java 语义手写推算的，没有用真机上的 JDK 逐条对照执行；其中非 ASCII 大小写和 `trim` 的几个边界值建议后续用真机 Java 跑一遍确认。
> - 字符大小写映射用的是 Rust 的 Unicode 表，与设备上 JDK 的 Unicode 版本可能有极少数差异。
> - 实例调静态方法只补了脚本类的分支；Java 对象走反射，本来就不受影响。

### 🔵 I-13 热路径重复 JNI 与分配
- `java::is_class` 无缓存（java.rs 2137-2150），每次静态调用、字段访问都跨 JNI。
- `script_class_name`（1484-1543）每次分配多个 String 并全表扫描 `classes`。
- `find_func` 每次 clone 整个候选 Vec（2158）；`class_stack.clone()`（5500）；`static_imports.clone()`（5548 / 4480）。
- for-each 全量物化（4017-4035 + java.rs 2009-2048），惰性或无限迭代器会 OOM。
> **补充（2026-12-19，第三轮）**：for-each 已改成惰性迭代。Java 对象先取 `iterator()` 存成全局引用，循环每轮只取一个元素（`java::make_iter` / `java::iter_next`，`exec_for_each_iter`）；对象没有 `iterator` 方法（数组等）时退回原来的全量物化。无限或惰性序列不再 OOM。
> **行为变化**：Java 集合现在是按真实迭代器逐个取，循环体里直接增删正在遍历的集合会像 Java 的 for-each 一样抛 `ConcurrentModificationException`（以前是先拷贝一份快照，不会抛）。
> **仍未做**：`script_class_name` 找不到类名时的全表后缀扫描（只在查找失败的路径上执行，优先级低）。
> **真机验证**：`fix-i13-foreach-lazy`（List 上 break；`Stream.iterate` 生成的无限序列包成 Iterable，取到 5 为止）输出 `6 4 120 5`；`fix-i13-foreach-continue`（Set 上 continue）输出 `ac`；`fix-i13-foreach-not-iterable`（非 Iterable 对象）返回码 2，报 `java.lang.Object@… is not iterable`；`ROUND2 151/151`，崩溃缓冲区为空，进程存活。
>
> **补充（2026-12-19，第二轮）**：又改了两处——`script_class_name` 在名字不含点号时不再分配替换串，类表为空时直接返回；`find_func` 在候选表只有 0 或 1 个时不再克隆整张表；`declare` 路径上的第二处 `class_stack.clone()` 同样加了空判断。
> **仍未做**：`script_class_name` 找不到类名时的全表后缀扫描；for-each 全量物化（惰性 / 无限迭代器仍会 OOM，需要跨 JNI 的迭代器句柄，改动大）。
> **真机验证**：`fix-i13-script-class`（循环 50 次调用脚本类方法）输出 `200 I13Box`；`ROUND2 148/148`，崩溃缓冲区为空，进程存活。没有测提速幅度。
>
> **第一轮（2026-12-19）**：改了三处：
> - `java::is_class` 加了会话内缓存 `class_exists`（含否定结果）。每次 eval 开始和 `import` 变化时整体清空，所以同一份脚本里 `loadDex` 之后用到新类不受影响（除非这个名字在加载前已经被查过一次）。
> - `class_stack.clone()`、`static_imports.clone()`：类栈 / 静态导入为空时不再克隆，改为借用或按索引访问。
>
> **未做**：`script_class_name` 的字符串分配和全表扫描、`find_func` 的候选表克隆、for-each 全量物化（惰性 / 无限迭代器仍会 OOM）。
>
> **真机验证**（debug 自检广播）：`fix-i13-unknown-class`（循环后引用不存在的类名，返回码 2，报 `Undefined variable: NoSuchI13`）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 145/145`，崩溃缓冲区为空，进程存活。没有测提速幅度。

---

## 2. typecheck.rs（泛型类型检查）

### 🔴 T-1 类型检查错误没有行列号
**位置**：typecheck.rs:15-18（`check` 入口），全文所有 `Err(format!(...))`
**说明**：`Stmt` / `Expr` 不带位置信息，`format_eval_error`（interp.rs:627）只加 `EvalError: ` 前缀。解析错误有 `at line N`，类型错误只有一句 `variable x might not have been initialized`，几万行脚本里无法定位。而且任何 Err 都会让整段脚本拒绝执行。
**建议**：短期在 `Ctx` 维护「顶层语句序号 + 当前函数 / 类名」拼进消息；根本解法见 P-9。
> ✅ **已修复（短期方案）**（2026-12-19）。类型检查错误末尾现在带所在位置：顶层语句序号、函数名、方法名和类名，由内到外依次附加。只有「整段脚本拒绝执行」这一点没变。
>
> **补充（2026-12-19）**：顶层语句现在带行号，见 P-9。函数 / 方法体内的错误仍没有行号。
>
> **真机验证**：
> - 顶层语句出错：`variable x might not have been initialized (in top-level statement 4)`。
> - 方法内出错：`… (in method C.m) (in class C)`。
> - 顶层函数内出错：`… (in function f)`。
> - 语句序号按全部顶层语句计算，类、函数、import 声明也占序号。

### 🔴 T-2 `while(true){...break;}` 之后读取循环内赋值的变量被误报「未初始化」
**位置**：typecheck.rs:1168-1180（`Stmt::While` 无条件 `restore_assignments`）、1459-1465（`Expr::Var` 检查）
**触发**：
```java
int x;
while (true) { x = 1; break; }
print(x);     // javac 合法；typecheck 报 might not have been initialized，整段脚本拒绝执行
```
`for(;;){x=1;break;}` 同理。
**建议**：cond 为常量 `true` 时不 restore；或把「可能未初始化」降为运行期检查。
> ✅ **已修复**（2026-12-19）。`while (true)` 和 `for (;;)` 的循环体一定会执行到，循环结束后不再回滚循环体内的赋值状态；条件非常量时仍回滚。
>
> **需知**：判定只看条件是否为字面量 `true`，比 javac 略宽松。`while (true) { if (c) break; x = 1; }` 这种先 `break` 再赋值的写法 javac 会拒绝，这里会放行，运行时读到的是声明类型的默认值。
>
> **真机验证**：
> - `int x; while (true) { x = 1; break; } print(x);` 输出 `1`。
> - `int x; for (;;) { x = 2; break; } print(x);` 输出 `2`。
> - `while (false) { x = 1; } print(x);` 仍报 `variable x might not have been initialized`。

### 🟡 T-3 方法类型参数与类类型参数同名时被错误替换
**位置**：typecheck.rs:2104-2135
**说明**：`params` 先用 `class_map` 替换，形参里的方法级 `T` 被换成类实参，之后 `method_tmap` 推断不到。`class Box<T>{ <T> T id(T x){return x;} }` + `Box<String> b; b.id(1)` 报 incompatible。javac 对这种遮蔽本身也报错，所以不算退步，但错误信息会误导。
**建议**：`class_map` 替换时跳过方法类型参数名。

> ✅ **已修复**（2026-12-19）：实例方法调用检查里，用类实参替换形参时跳过该方法自己声明的类型参数名（typecheck.rs，脚本类方法分支）。构造器不能声明类型参数，Java 方法分支本来就不做这步替换，均未改。
> **真机验证**（debug 自检广播）：新增 `fix-t3-shadow-tvar`（`Box<String>` 上调 `<T> T id(T)` 传 `1`）和 `fix-t3-shadow-tvar-nested`（遮蔽时推断与显式 `<String>` 调用）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 79/79`，进程存活。
> **需知**：这里只保证不再误报；这种写法 javac 本身会报错，解释器仍然放行。

### 🔵 T-4 `is_known_class` 对每个简单名重复做逐包探测
**位置**：typecheck.rs:267-290
`class_exists` 缓存的是展开后的全名，`is_known_class(name)` 本身没有按 name 缓存，每个 `Foo.bar()` 调用点都重跑 wildcard 循环 + `format!`。建议加 `known_class_cache: HashMap<String, bool>`。
> ✅ **已修复**（2026-12-19）。按建议加了 `known_class_cache`，`is_known_class` 按脚本里写的原始名字缓存结果（含否定结果）；脚本类、导入、通配导入在一次检查内固定，缓存不会失效。
> **真机验证**（debug 自检广播）：新增 `fix-t4-known-class-cache-ok`（`import java.util.*;` 后多次使用 `List`、`ArrayList`、`Map`、`HashMap`）和 `fix-t4-known-class-cache`（不存在的名字仍返回码 2，报 `Undefined variable: NoSuchT4`）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 140/140`，崩溃缓冲区为空，进程存活。
> **需知**：没有单独测提速幅度，只是去掉了重复的探测和字符串拼接。

---

## 3. parser.rs / lexer.rs / ast.rs（前端）

优先级表与 Java 完全一致，`>>` / `>>>` / `>>=` 最长匹配正确，没有不消费 token 的死循环；问题集中在字面量与边角语法。

### 🔴 P-1 ★ C 风格数组声明 `int a[];` 解析失败
**位置**：parser.rs:423-431（`skip_brackets` 只用 `peek_at` 数，不推进 `pos`）；1257、1279、1093、2287、2343 五处调用后都没有 `self.pos +=`
**触发**：`int a[] = new int[2];`、`class F { int a[]; }`、`for (int a[] : xs)` 都报 `expected Semi, found LBracket`。
**建议**：统一改成 `let n = self.skip_brackets(); self.pos += n; let dims = n / 2;`（1184 / 1324 / 1958 行已经是这种写法）。
> ✅ **已修复**（2026-12-19）。局部变量声明（含 `a, b[]` 多变量）、for-each 元素、类字段（含多字段）、record 组件四处在统计 `[]` 后都会推进 `pos`；形参和 lambda 形参原本已处理。
>
> **真机验证**：
> - `int a[]; a = new int[2]; a[1] = 3; int b[] = new int[]{1, 2};` 输出 `3,1`。
> - `class F { int a[]; int x, y[]; }` 两个字段都能赋值和读取，输出 `4,5`。
> - `int sum(int a[])` 配合 `for (int x[] : new int[][]{{1,2},{3}})` 输出 `16`。
> - `int a[2];` 仍报解析错误（`expected Semi`）。

### 🔴 P-2 ★ lambda 的数组形参 `(String[] a) -> ...` 解析失败
**位置**：parser.rs:1843-1848
```rust
ty = self.parse_type_without_dims()?;   // 不消费 []
let n = self.expect_ident()?;           // 遇到 '[' 报 expected identifier
```
**触发**：`Function<String[], Integer> f = (String[] a) -> a.length;`
**建议**：改用 `self.parse_type()`。
> ✅ **已修复**（2026-12-19）。lambda 形参类型改用 `parse_type()`，`String[]` 计入 `dims`。
>
> **真机验证**：`Function<String[], Integer> f = (String[] a) -> a.length;` 对两个元素的数组输出 `2`。

### 🔴 P-3 字符串里的代理对 `\uD83D\uDE00` 被当成非法转义
**位置**：lexer.rs:224-230、697-703
`char::from_u32(0xD83D)` 返回 None，Java 中合法的 emoji 写法直接报 `Illegal unicode escape`。char 字面量路径（287 行）却允许孤立代理项，两处不一致。
**建议**：解析为 u16，高位代理后紧跟低位代理时合并成完整字符。
> ✅ **已修复**（2026-12-19）。字符串与文本块的 `\uXXXX` 统一解析为 UTF-16 码元：高位代理后面紧跟 `\u` 形式的低位代理时合并成一个字符；不足 4 位或非十六进制时报 `Illegal unicode escape`。
>
> **限制**：引擎的字符串是 Rust `String`（UTF-8），存不下孤立代理项。`"\uD83D"` 这类写法不报错，但会变成 U+FFFD（与 Java 编码器对孤立代理项的处理一致），而 Java 中它仍是长度 1 的代理项。长度和下标按码点计算的问题见 I-3，未修。
>
> **真机验证**：`"\uD83D\uDE00"` 与文本块里的同一写法都输出 😀。成一个 char。

### 🔴 P-4 八进制转义 `\101` 静默产出错误值
**位置**：lexer.rs:232-235、294、705-709
兜底分支原样保留反斜杠，`"\101"` 变成 4 个字符 `\ 1 0 1`（Java 为 `"A"`）；`'\101'` 报 `Unclosed character literal`。不报错但值错。
**建议**：`0`–`7` 开头读取 1–3 位八进制；其他非法字母按 Java 报错。
> ✅ **已修复**（2026-12-19）。字符串、字符字面量、文本块三处都支持八进制转义（`\0`–`\377`，首位 4–7 时最多 2 位，与 Java 一致）。未知转义（如 `\q`）由「原样保留反斜杠」改为报 `Illegal escape character`。
>
> **需知**：依赖旧有宽松行为的脚本会受影响，例如 `"C:\Users\name"` 以前得到 `C:\Users\name` 原样字符串，现在报错（Java 同样报错，需写成 `\\`）。
>
> **真机验证**：
> - `"\101\0\7"` 输出 `A` 加两个控制字符；`"\101".length()` 为 1。
> - `"\400\377".length()` 为 3（`\400` 在 Java 中就是 `\40` 加字符 `0`）。
> - `char c = '\101';` 输出 `A`；文本块 `"""\101"""` 输出 `A`。
> - `"\q"` 报 `Illegal escape character`。

### 🔴 P-5 `Long.MIN_VALUE` 字面量写不出来
**位置**：lexer.rs:417-430
`9223372036854775808L` 用 `parse::<i64>()` 溢出，报 `Illegal integer`。`-2147483648` 在 parser.rs:1488 有特例，long 没有。
**建议**：按 u64 解析，等于 2^63 时发带标记的 Long token，由 parser 与前面的 `-` 折叠。
> ✅ **已修复**（2026-12-19）。十进制 long 字面量按 u64 解析：等于 2^63 且前一个 token 是 `-` 时产出 `Long`（值为 `i64::MIN`），解析一元负号时折叠成 `Expr::Long(i64::MIN)`；其他超上限的报 `integer number too large`。十六进制 / 二进制 long 字面量原本就按位回绕，`0x8000000000000000L` 无需改动。
>
> **需知**：判定依据是前一个 token 是否为 `-`，所以 `x - 9223372036854775808L`（二元减法）也会被放行并得到 `x - Long.MIN_VALUE`，Java 对此报编译错误。属宽松处理，不影响正确写法。
>
> **真机验证**：
> - `long x = -9223372036854775808L;` 满足 `x == Long.MIN_VALUE`，`x - 1` 等于 `Long.MAX_VALUE`。
> - `0x8000000000000000L` 等于 `Long.MIN_VALUE`。
> - 单独写 `9223372036854775808L` 报 `too large`。

### 🔴 P-6 ★ 递归下降没有深度上限，深嵌套输入直接崩溃
**位置**：parser.rs:1683 → 1789 → 1368 → …，每层 `(` 约 7 个栈帧
**说明**：`print(` + 20000 个 `(` 会栈溢出 SIGSEGV，整个宿主 App 随之退出；Android 线程栈通常只有 1MB。这是脚本引擎的 DoS 面。
**建议**：`Parser` 加 `depth`，在 `parse_statement` / `parse_expr` / `parse_class_body` 入口检查（上限 256 左右），返回 `Err("expression nesting too deep")`。
> ✅ **已修复**（2026-12-18）。`Parser` 增加 `depth`，`parse_statement` / `parse_class_body` 上限 256，`parse_expr` 上限 128。表达式上限没有采用 256：实测一层括号要经过约 15–20 个栈帧，256 层在 1MB 线程栈上先于检查触发栈溢出（真机复现过 SIGSEGV），128 层留有余量。超限返回 `EvalError: expression nesting too deep`。
>
> **真机验证**：100 层括号正常求值输出 `1`；300 层与 20000 层均返回错误码 2 且报 `nesting too deep`，进程存活。

### 🟡 P-7 整数字面量宽度规则三种进制不一致
**位置**：lexer.rs:415-422、453
`037777777777`（Java 为 int -1）报 too large；`0777777777777` 静默变成 8589934591；`0x1FFFFFFFF` 静默接受。

> ✅ **已修复**（2026-12-19）：三种进制的无后缀 int 字面量统一按 Java 规则（lexer.rs）：八进制、十六进制、二进制允许填满 32 个位并按补码解释（`037777777777`、`0xFFFFFFFF` 都是 -1），超过 32 位报 `integer number too large`；十进制上限仍是 2147483647（`-2147483648` 特例保留）。带 `L` 后缀的字面量规则未改。
> **真机验证**（debug 自检广播）：新增 `fix-p7-int-width`（三种进制在 32 位边界上的取值）及八进制、十六进制、二进制各一个越界报错用例；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 83/83`，进程存活。
> **需知**：期望值按 Java 规则手算，未在真机 JDK 上对照执行（第一版期望值就手算错了两处，以引擎输出对照 Java 规则后改正）。带 `L` 且超出 64 位的十六进制、二进制字面量报的是 `Illegal hexadecimal number` 一类信息，而不是 `integer number too large`，与 javac 措辞不同，未改。

### 🟡 P-8 字符串字面量允许裸换行
**位置**：lexer.rs:196-198。漏写右引号时会吞到下一个 `"`，报错行号是起始行。

> ✅ **已修复**（2026-12-19）：字符串字面量里遇到未转义的换行（`\n` 或 `\r`）立即报 `unclosed string literal`，行号为字符串起始行，不再继续向后找引号（lexer.rs）。转义的 `\n` 不受影响。
> **真机验证**（debug 自检广播）：新增 `fix-p8-unclosed-string`（第 2 行漏写右引号，期望报 `line 2: unclosed string literal`）和 `fix-p8-multiline-allowed`（转义 `\n` 仍正常）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 85/85`，进程存活。
> **需知**：字符字面量（单引号）没有做同样的检查；文本块（`"""`）本实现不支持，未涉及。

### 🟡 P-9 AST 节点没有行列号
**位置**：lexer.rs:74-78（`Token` 无 col）、ast.rs 全部节点。这是 T-1 和运行期错误无位置的根因。
> ✅ **部分修复（没有改 AST）**（2026-12-19）。AST 节点仍然不带位置，改为给顶层语句记起始行：
> - `parser::parse_with_lines` 返回每个顶层语句首个 token 的行号，`parse` 仍返回语句列表。
> - 类型检查错误带上行号：`… (in top-level statement 3 (at line 3))`。
> - 顶层语句的运行期错误带上行号：`… (at line 3)`。
>
> **第三轮（2026-12-19）**：函数、方法体内的语句出错时带上行号。做法没有改 AST：解析器在 `parse_block_stmts` 里记下每个 `{ ... }` 语句列表各语句的起始行，按语句列表的缓冲区地址存进 `block_lines`；`exec_list` 出错时按地址和语句下标查行号，追加 ` (at line L)`，最内层已有行号时不再叠加外层。`define_func` 深拷贝函数定义时把行号表对应到新地址。
> **真机验证**：`fix-p9-body-line`（顶层函数第 4 行空指针）报 `… (at line 4)` 加 `at p9h()`；`fix-p9-method-line`（脚本类方法 `if` 块里第 5 行空指针）报 `… (at line 5)` 加 `at P9M.f()`；`fix-p9-body-ok`（正常函数）输出 `10`；`ROUND2 155/155`，崩溃缓冲区为空，进程存活。
>
> **第四轮（2026-12-19）**：又补了两处。
> - **类型检查错误在体内也有行号**：`Ctx::check_block` 出错时按同一张行号表定位，输出 `(in statement at line L)`；嵌套块里内层、外层各带一个。
> - **函数体里的嵌套块运行期也有行号**：顶层函数定义改成按 `Rc` 共享（`Stmt::Func(Rc<FuncDef>)`），注册进函数表时不再深拷贝，体内的嵌套块地址不变，行号表查得到。
> **真机验证**：`fix-p9-tc-body-line`（函数第 4 行用了未初始化变量）报 `… (in statement at line 4) (in function p9l)`；`fix-p9-tc-nested-line`（方法 `if` 块里第 6 行）报 `… (in statement at line 6) (in statement at line 3) (in method P9N…)`；`fix-p9-rt-nested-line`（函数 `if` 块里第 4 行空指针）报 `… (at line 4)`；`ROUND2 158/158`，崩溃缓冲区为空，进程存活。原有用例 `t1-method-location`、`t1-function-location` 的期望文本加上了行号。
>
> **第五轮（2026-12-19）**：P-9 剩余项收尾。
> - **lambda 体行号**：创建闭包时闭包体是拷贝出来的，`clone_body_with_lines` 把行号表对应到新地址。
> - **静态初始化块行号**：多个 `static { }` 是拼接进 `static_init` 的，地址和单独解析的列表不同；解析器改为在类体解析完后按拼接后的地址登记，运行期类定义被再次拷贝的两处（注册类表、`init_statics`）也对应到新地址。
> - **实例初始化块行号**：同样在类注册时对应行号表。
> - **`>>` 列号**：核实后不是问题。`List<List<String>>` 的 `>>` 被改写成第一个 `>` 的 token，没有插入新 token，列号本来就是对的。
> **真机验证**：`fix-p9-lambda-line` 报 `(at line 4)`；`fix-p9-static-init-line` 报 `(at line 6)` 加 `at P9S.<clinit>`；`fix-p9-instance-init-line` 报 `(at line 5)` 加 `at P9T.<instance init>`；`ROUND2 161/161`，崩溃缓冲区为空，进程存活。
>
> **仍未做**：
> - 静态初始化块、实例初始化块内部的嵌套块（`if` / `for` 的块）出错时，报的是块里外层语句的行号，不是嵌套块里那条语句的行号。原因：类定义注册进类表和执行静态初始化时都会整体拷贝，块内嵌套块的地址随之改变，行号表只对应了最外层的语句列表；要对应到嵌套块需要写一个遍历全部语句类型的访问器。实测过（临时用例：`static { if (true) { 空指针 } }` 报的是 `if` 所在行）。方法体不受影响，方法定义按 `Rc` 共享，没有拷贝。
> - lambda 体出错时自检输出里两条错误文本连在一起：一条是执行过程中写到错误流的，一条是最终返回的错误，自检把它们拼在一起显示，不是引擎的错误文本缺换行。
>
> **第二轮（2026-12-19）**：解析错误带上列号。`tokenize_with_cols` 返回每个 token 首字符的列号（按 Unicode 字符计，从 1 起），`Parser::err` 输出 `Parse error at line L col C: …`。
> **真机验证**：`fix-p9-parse-col`（第 2 行第 16 列的 `;`）报 `Parse error at line 2 col 16: unexpected token: P(Semi)`；`ROUND2 152/152`，崩溃缓冲区为空，进程存活。
>
> **真机验证**（debug 自检广播）：新增 `fix-p9-tc-line`（第 3 行的类型错误，报 `in top-level statement 3 (at line 3)`）、`fix-p9-runtime-line`（第 3 行的空指针，报 `(at line 3)`）、`fix-p9-last-line-ok`（末行正常执行）；原有用例 `t1-top-level-location` 的期望文本已同步加上行号；`ROUND2 145/145`，崩溃缓冲区为空，进程存活。

### 🟡 P-10 `a < b && c > d` 被当成泛型声明
**位置**：parser.rs:385-414、584-597。语句级比较表达式报 `unclosed generic argument list`。

> ✅ **已修复**（2026-12-19）：语句以「标识符 `<`」开头、被误判为泛型声明时，若解析以 `unclosed generic argument list` 失败，则退回原位置按表达式语句解析（parser.rs `parse_stmt`）。只有这一种错误会回退，其它声明错误照常上报。
> **真机验证**（debug 自检广播）：新增 `fix-p10-compare-expr-stmt`（`a < b && c > d;` 语句，修复前报上述错误）、`fix-p10-compare-stmt` 和 `fix-p10-compare-parens`（赋值、`if` 条件、三目中的同类比较，修复前即正常）、`fix-p10-generic-still-works`（泛型声明不受影响）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 89/89`，进程存活。
> **需知**：这是「先按声明试、失败再回退」的做法，不是改成精确的语法判断。真正写错的泛型声明（例如 `List<String x;`）仍会得到原来的报错；但「泛型实参表恰好闭合」的误判（如 `a < b, c > d;` 这类）不在本次覆盖内，未测试。

### 🟡 P-11 强制转换靠「首字母大写」启发式
**位置**：parser.rs:174-180、1548。小写类名 `(foo) x` 不被识别；大写变量 `(Flag) x` 被当成 cast。

> ✅ **已处理**（2026-12-19，仍是启发式，只是补了两个判据）：
> - **小写类名**：解析前预扫脚本里声明的 `class` / `interface` / `enum` 名字，声明过的类型不论大小写都按强转处理，`(foo) x` 可用。
> - **大写变量**：`(X) - 1`、`(X) + 2` 在 X 不是基本类型、脚本里也没声明这个类时，按二元运算处理；基本类型强转 `(int) -x` 不受影响。
> **真机验证**（debug 自检广播）：新增 `fix-p11-lowercase-cast`、`fix-p11-upper-var-minus`、`fix-p11-upper-var-plus`、`fix-p11-cast-minus-kept`、`fix-p11-upper-class-cast`；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 94/94`，进程存活。
> **未解决/需知**：
> - 解析阶段没有符号表，大写名到底是什么仍靠猜。小写变量后跟一元运算（`(x) - 1`）本来就走表达式；但「脚本里声明过的大写类名恰好也是变量名」等重叠情况仍会误判。
> - 只认识脚本里声明的类和首字母大写的外部类；小写或带包名的 Java 类（如某些内部库类）不能用于强转。
> - 修复前没有单独跑这几条用例确认失败，依据的是本节描述的现象。

### 🟡 P-12 `ANON_COUNTER` 是进程级静态
**位置**：parser.rs:9、1872-1875；interp.rs:4714-4722。同一脚本两次 parse 得到不同类名；REPL 重跑时 `classes` 里 `$anonN` 条目只增不减。
> ⏸️ **暂不修改**（2026-12-19）。类名唯一是现有设计有意为之：脚本实例按类名查找方法，若改成每次 parse 从 0 计数，重跑后上一轮创建的匿名类实例会解析到新一轮的方法定义。`classes` 随会话销毁整体释放，只在长时间不销毁的 REPL 会话里累积。要消除累积，需要先让实例直接持有类定义而不是类名。

### 🟡 P-13 其他
- ✅ 可变参数不在末位（1319-1322）：已修复（2026-12-19）。`int f(int... a, int b)` 报 `varargs parameter must be the last parameter`；顶层函数与类方法两处参数列表都检查。
- ✅ `1e400` 静默变成 inf（443-448）：已修复（2026-12-19）。double 与 float 字面量溢出为无穷大时报 `floating-point number too large`，与 Java 一致；`1e300`、`1e30f` 正常。
- 真机验证：`int f(int a, int... b)` 调用输出 `3`，上述两个报错用例返回码为 2 且错误信息正确。
- ✅ 省略返回类型的方法带类型形参 / 类型形参列表（2026-12-19）：`add(int a, int b) { return a + b; }` 和 `<T> add(T a) { return a; }` 都能解析并执行（原来报 `expected RParen` / `expected method or field declaration after type parameters`）。
- ✅ `sealed`、`yield` 作普通名字（2026-12-19）：`sealed` 只在后面（跳过其余修饰符）是 class / interface / enum / record / 注解时才当修饰符，`sealed = 1;` 是普通赋值；`yield(1);`（后面紧跟 `(`）和 `yield = 2;` 按方法调用 / 赋值处理，switch 表达式里的 `yield 10;` 不变。
- ✅ 十六进制浮点的报错（2026-12-19）：仍然不支持 `0x1p3`、`0x1.8p1`，但不再被拆成整数加标识符而报出不相干的错误，改为明确报 `hexadecimal floating-point literals are not supported`。
- 真机验证：`add13(2, 3)` 输出 `5`，`<T>` 版本输出 `7`，`sealed` 赋值后输出 `1`，定义 `int yield(int x)` 后 `yield(1)` 输出 `2`，switch 里 `yield` 输出 `10`，`0x1p3` 返回码 2 且报错信息正确；主机端单元测试 9 项通过；全量自检 `ROUND2 128/128`，崩溃缓冲区为空。
- ✅ `yield (1);` 带空格的解析差异（2026-12-19）：token 现在记录前面是否有空白或注释，`yield` 后面紧跟 `(` 才当方法调用，中间有空白或注释时按 yield 语句处理，与 Java 一致。真机验证：switch 表达式里 `yield (10);` 和 `yield /*c*/ (30);` 输出 `30`，`print(yield(1));` 仍输出 `2`，switch 外的 `yield (1);` 报 `yield outside of a switch expression`；`ROUND2 138/138`，崩溃缓冲区为空。
- 可变参数不要求在末位（1319-1322）。
- `sealed = 1;`、`yield(1);` 被关键字吃掉（149-163、832）。
- 不支持十六进制浮点 `0x1p3`，报错信息误导（lexer.rs:319-349）；`1e400` 静默变成 inf（443-448）。

### 🔵 P-14 优化
- `try_parse_lambda` 对嵌套括号 O(n²)，4096 token 截断（parser.rs:607-625、1809-1831）。
- 词法器每个运算符构造 3 个临时 String（lexer.rs:484、496、512）。
- `TypeRef` 派生的 `PartialEq` 让 `String != java.lang.String`（ast.rs:6-14）。
> **补充（2026-12-19，第二轮）**：`try_parse_lambda` 的括号扫描加了配对下标配对表（`Parser.paren_pairs`），同一个 `(` 只扫描一次，内层括号的配对结果也会被后续调用点复用。
> **仍未做**：4096 token 的扫描窗口上限没改（超过仍放弃识别 lambda）；`TypeRef` 的 `PartialEq` 没改（改了会影响所有按类型名比较的地方）。
> **真机验证**：`fix-p14-lambda-nested`（带嵌套括号的 lambda、循环调用）输出 `182 21`；`fix-p14-unbalanced`（括号不配对）返回码 2，报 `Parse error at line 1: expected RParen`；`ROUND2 148/148`，崩溃缓冲区为空，进程存活。
>
> **第一轮（2026-12-19）**：词法器一项已修复。运算符 / 标点不再为每个符号拼 4 / 3 / 2 个字符的临时 String，改为直接比较字符；数字字面量没有 `_` 分隔符时不再额外分配一份。
> **未做**（第一轮时）：`try_parse_lambda` 的嵌套括号扫描和 4096 token 截断没改（第二轮已改扫描，见上）；`TypeRef` 的 `PartialEq` 没改（改了会影响所有按类型名比较的地方）。
> **真机验证**：`fix-p14-ops`（`>>>=`、`<<=`、`>>=`、`>=`、`&&`、`<=`、`? :`、`++`，以及带 `_` 的十进制 / 十六进制 / 二进制字面量）输出 `9 8 31.5`；`ROUND2 145/145`，崩溃缓冲区为空，进程存活。

---

## 4. java.rs（JNI 桥）

30 个桥接签名与 Kotlin 侧 `@JvmStatic` 声明逐一核对一致，未发现签名错误。

### 🔴 J-1 ★ 对象数组实参回写没有分帧，≥512 个元素直接 abort
**位置**：java.rs:1410-1462（`sync_args_back`）
```rust
for j in 0..len {
    let e = env.get_object_array_element(&boxed, j)?;   // 局部引用全部留在 invoke 的 scoped(16) 帧里
    out.push(from_java_inner(env, e)?);
}
```
**触发**：`String[] a = new String[600]; Arrays.asList(a);` → `local reference table overflow (max 512)` 崩溃。`to_java` / `from_java_inner` 都按 256 分帧，唯独这里漏了。`if let Ok(vals) = read` 还会把同步失败静默吞掉。
**建议**：按 256 分帧；失败时记日志。
> ✅ **已修复**（2026-12-18）。`sync_args_back` 的对象数组回写按 256 个元素一批开 / 弹局部引用帧，批内失败也保证帧平衡；回写失败不再被 `if let Ok` 吞掉，`sync_args_back` 改为返回 `Result`，两处调用点用 `?` 上报，脚本得到明确错误而不是带着旧数据继续执行。
>
> **真机验证**：`SubclassProbe` 新增 `j1-big-object-array`（600 元素 `Arrays.asList`）、`j1-writeback`（600 元素 `Arrays.fill` 后回读）均通过，进程存活。

### 🔴 J-2 多维数组从 Java 回传后退化成 `Object[]`
**位置**：java.rs:1053-1075（`class_name_to_elem`）
`"[[I"` 去掉一个 `[` 后剩下 `"[I"`，既不是基本类型标记也不是 `L...;`，原样返回；之后 `to_java` 对它调 `is_class("[[I")`，Kotlin 侧扫 30 个包后失败，变成 `Object[]`。`int[][] m = javaCall(); other(m);` 时 `other(int[][])` 匹配失败。
**建议**：递归处理 `format!("{}[]", class_name_to_elem(rest))`。
> ✅ **已修复**（2026-12-19）。`class_name_to_elem` 对 `[` 开头的描述符递归剥层，`[[I` 现在得到 `int[][]`，回传 Java 时是真正的二维数组。
>
> **真机验证**：`Array.newInstance(int[].class, 2)` 强转成 `int[][]` 后，`getClass().getName()` 为 `[[I`，`Arrays.deepToString` 输出 `[[7, 8], [0, 0, 0]]`，`m[1][2]` 为 0。外层数组的元素初始为 null（与 Java 一致），直接对 null 元素取下标会报错。

### 🔴 J-3 被吞掉的 Java 异常污染 `LAST_THROWABLE`，后续 `throw "字符串"` 绑错 catch 变量
**位置**：java.rs:604-615、2119-2135；interp.rs:3745-3749、4157
**触发**：
```java
try { api(Foo.class);  /* Foo 是脚本类，解析失败被吞 */ throw "boom"; }
catch (Exception e) { print(e); }   // e 是 IllegalArgumentException: Class or variable not found: Foo
```
**建议**：错误通道改为携带 `Option<GlobalRef>`；短期：`Stmt::Throw` 非 Obj 分支先 `clear_throwable()`。
> ✅ **已修复（短期方案）**（2026-12-19）。`keep_throwable` 改为总是写入：抛出的是对象时保留该对象，不是对象（字符串、数字等）时清空残留的异常实体。该函数只有 `Stmt::Throw` 一个调用点，不影响 Java 调用出错时的异常记录。
>
> **真机验证**：`try { Object c = NoSuchClassxyz.class; throw "boom"; } catch (e) { print(e); }` 输出 `boom`。

### 🟡 J-4 自引用数组转 Java 时无限递归
**位置**：java.rs:741-748、1315-1324。`Object[] a = new Object[1]; a[0] = a; f(a);` 栈溢出 abort。建议加深度上限。

> ✅ **已修复**（2026-12-19）：按建议加了深度上限。`to_java` 用线程局部的嵌套计数，超过 64 层返回 `array nesting too deep or self-referencing array`，不再栈溢出（java.rs）。
> **真机验证**（debug 自检广播）：新增 `fix-j4-self-array`（自引用数组传给 Java，期望返回码 2 和上述错误信息，进程存活）和 `fix-j4-deep-array`（二维数组转 Java 后 `Arrays.deepToString` 正常）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 96/96`，进程存活。
> **需知**：
> - 上限是按「嵌套深度」算的，不是真正检测自引用；嵌套超过 64 层的合法数组也会被拒绝，实际脚本里很少见。
> - 只覆盖了 `to_java` 这一条转换路径；报告里提到的另一处（1315-1324，取回/拷贝方向）没有单独加防护，也没有构造用例验证。
> - 修复前没有在这台设备上复现崩溃，依据的是报告描述。

### 🟡 J-5 `LambdaHandle` 回传脚本后失去身份
**位置**：java.rs:1371-1380。`l.add(x -> x + 1); l.get(0).apply(1)` 报 `Method apply not found in LambdaHandle`。

> **已修复**：Kotlin `typeTag` 把 `LambdaHandle` 标成独立类型（13），Rust `from_java_inner` 按其中的 id 把它还原成原来的闭包（`interp::lambda_value_by_id`）；id 为负数的 `ScriptHandle`（方法引用）同样还原成 `Value::MethodRef`（`java::method_ref_value_by_id`）。还原不依赖捕获作用域的拷贝，拿回的就是原闭包。
>
> **真机验证**（2026-12-19，debug 自检广播）：新增 `fix-j5-lambda-roundtrip`（`fn1 = v -> v + 1; back = java.util.Objects.requireNonNull(fn1); print(back(5));` → `6`）和 `fix-j5-methodref-roundtrip`（`mr1 = String::valueOf; back2 = java.util.Objects.requireNonNull(mr1); print(back2(42));` → `42`）；全量回归 `ROUND2 102/102`，崩溃缓冲区为空，进程存活。报告原句里 `l.get(0).apply(1)` 这种直接在返回值上调接口方法的写法未单独测；经 `Object[]` / `List` 取出再强转成接口后调用的场景由既有 `i7-lambda-*` 用例覆盖。
>
> **说明**：验证时曾把变量命名为 `f` 而失败，原因不是本项缺陷——自检的 ROUND2 用例共用同一个会话，前面的用例已把 `f` 声明成 `IntSupplier`，后续赋值会按声明类型转成接口代理。脚本里对已声明为函数式接口的变量重新赋 lambda 会得到代理对象而不是闭包。

### 🟡 J-6 `lock_monitor` 未分帧
**位置**：java.rs:2281-2290。`for (...) synchronized(Foo.class) {}` 约 300 次即局部引用表溢出。

> ✅ **已修复**（2026-12-19）。`lock_monitor` 整体包进 `scoped(env, 8, ..)` 局部引用帧（java.rs），`synchronized (Foo.class)` 每次创建的字符串、桥接返回的 Class 对象在返回前随帧释放；返回的 `GlobalRef` 不受影响。
> **真机验证**（debug 自检广播）：新增 `fix-j6-lock-class-loop`（循环 1000 次，每次分别对 `String.class` 和一个 Java 对象 `synchronized`，输出 `2000`）；全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`ROUND2 99/99`，崩溃缓冲区为空，进程存活。

### 🟡 J-7 `system_arraycopy` 目标偏移未做溢出检查
**位置**：java.rs:1730-1744。release 下回绕通过检查后索引 panic，用户看到 `internal interpreter error (panic)` 而不是 `ArrayIndexOutOfBoundsException`。

> ✅ **已修复**（2026-12-19）。目标端边界检查由 `dp + len > d.len()` 改为 `dp.checked_add(len)?`（java.rs `system_arraycopy`），与源端一致；回绕或越界时返回 `None` 交回 JVM 抛原本的 `ArrayIndexOutOfBoundsException`。
> **真机验证**（debug 自检广播）：新增 `fix-j7-arraycopy-wrap`（目标偏移 `Long.MAX_VALUE` + 长度 2）和 `fix-j7-arraycopy-ok`（正常拷贝）。
> - 回绕用例返回码 2，进程存活，没有 panic。
> - **与上面的描述有出入**：这条用例最终抛的不是 `ArrayIndexOutOfBoundsException`，而是 `IllegalArgumentException: Static method arraycopy([I, Integer, [I, Long, Integer] ...`。原因是交回 JVM 后，`Long` 类型的偏移匹配不到 `(Object,int,Object,int,int)` 签名。也就是说，用 long 字面量写出的回绕场景在 JVM 侧先因实参类型被拒；int 范围内的偏移在 i64 上加长度不会回绕，到不了原来的 panic 点。
> - 全量回归 `ROUND2 99/99`（其余套件同上）。

### 🟡 J-8 方法引用与脚本对象注册表只增不减
**位置**：java.rs:150-155、174-182。建议按 `(Rc::as_ptr, name)` 去重。
> ✅ **已修复（部分）**（2026-12-19）。方法引用注册表增加去重索引：目标是脚本实例时按“实例指针 + 方法名”复用同一条，反复求值 `obj::method` 不再新增条目。目标是 Java 对象（`Value::Obj`）时通常命不中去重，因为每次克隆都会创建新的 JNI 全局引用，地址不同，行为与原来相同。脚本对象注册表没有改动：它本来就按实例指针去重，并且必须强引用到会话销毁，否则脚本把对象交给 Java 做监听器、脚本执行结束后会回调失败。
>
> **真机验证**：`String::toUpperCase` 作为方法引用在循环里取 300 次并调用，结果正常（输出 `AB`）。表不再增长没有直接测量，依据是代码路径。

### 🟡 J-9 `GlobalRef` 可能在创建线程之外被析构（待确认）
> ✅ **核查后无需修改**（2026-12-19）。查看了项目实际使用的 jni 0.21.1 源码（`wrapper/objects/global_ref.rs` 的 `GlobalRefGuard::drop`）：析构时先调用 `self.vm.get_env()` 取当前线程的 `JNIEnv`，失败则 `attach_current_thread()` 后再 `DeleteGlobalRef`，并不使用创建线程的 `JNIEnv*`。下文描述的"用创建线程的 JNIEnv"是旧版本的行为，与当前依赖不符。
**位置**：Cargo.toml `jni = "0.21.1", default-features = false`；lib.rs:542-550
没有 `java_vm` feature 时，jni 0.21 的 `GlobalRef` 析构器用创建线程的 `JNIEnv*` 调 `DeleteGlobalRef`。`ui{}` 在主线程创建的对象会在脚本线程或 destroy 线程被 drop。ART 上通常能工作，但不是 JNI 规范允许的用法。
**验证**：在交叉编译机上查看 `jni-0.21.1/src/objects/global_ref.rs` 的 Drop 实现。

### 🟡 J-10 其他
- `call_to_string`（348-359）：异常的 `toString()` 自身抛出时返回 None 且不清挂起异常，下一次 `call_bridge` 会把它当成那一次的错误。
- Byte / Short 回传统一变成 `Value::Int`（1342-1349），`f(byte)` 重载找不到。
- `wrapper()`（433-435）`get_method_id` 失败不清 `NoSuchMethodError`。

> **已修复**（2026-12-19，三个子项全部完成）：
> - `call_to_string`：任何一步失败（含 `toString()` 自身抛出）都清掉挂起异常再返回 `None`，由调用方用上下文文本兜底。
> - `wrapper()`：`get_method_id` 失败时先清异常再返回 `None`。这一项只做了代码检查，没有实测：包装类的构造器和 `intValue` 在 ART 上始终存在，真机上造不出失败路径。
> - Byte / Short 回传：**已修复**（2026-12-19）。`Value` 新增 `Byte` / `Short` 变体，只在三种情况下产生：Java 方法返回或数组元素为 `byte` / `short`、显式强转 `(byte)` / `(short)`、声明为 `byte` / `short` 的变量（含复合赋值的窄化）。回传 Java 时按原类型装箱，因此能匹配 `f(byte)` / `f(short)` 重载。一旦参与脚本运算就提升为 `Int`，与 Java 的窄类型提升一致；所以未声明类型的变量执行 `sb += 1` 之后会变成 `int`。数值运算、比较、判断真值、类型名、`instanceof Number` 等分支都已把两个新变体按整数处理；带兜底分支的匹配位置是逐处人工核对的，没有编译器提示，仍可能有个别遗漏。
>
> **真机验证**（debug 自检广播）：新增 `fix-j10-tostring-throws-caught`（宿主方法抛出 `toString()` 会抛错的异常，脚本 catch 后输出 `caught true`）和 `fix-j10-tostring-throws-uncaught`（同一异常不捕获，返回码 2；随后在同一会话里调用 `java.lang.Integer.MAX_VALUE` 正常输出 `2147483647`，说明挂起异常没有留到下一次桥接调用）。这两条用例没有在修复前的包上跑过，不能证明修复前一定失败。全量回归 `CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`L3 1/1`、`ROUND2 115/115`，崩溃缓冲区为空，进程存活。
>
> **Byte / Short 的真机用例**（宿主对象有 `f(byte)` / `f(short)` / `f(int)` 三个重载）：Java 返回的 `byte` / `short` 分别选中 `byte` / `short` 重载；`byte值 + 1` 选中 `int` 重载；`byte nb = 3` 和 `(byte) 5` 选中 `byte` 重载；普通整数仍选中 `int` 重载；`(byte) 300` 得 44、`(byte) 1.5` 得 1。

### 🔵 J-11 性能
- `hasMethod` / `isInterface` / `isInstance` / `isAssignable` 绕过 `bridge()` 缓存，每次 `find_class` + 解析签名；`is_instance` 在 catch 匹配、instanceof、cast 都是热路径。
- interp.rs:3247-3248 `has_static_method` + `call_static` 把实参完整 `to_java` 两遍。
- `prim_array_elems` 把 `byte[]` 全量展开成 `Vec<Value>`（32 倍内存）。

**状态（2026-12-19，真机实测）**：三项都已改。
- **大数组不再展开（2026-12-19）**：`byte[]` 等基本类型数组从 Java 回到脚本时，只有元素数不超过 4096 才展开成脚本数组；超过的保持为 Java 数组本身，不再复制。读取（`arr[i]`）走 `java.lang.reflect.Array.get`，按需取单个元素；`arr[i] = v` 按组件类型调用 `Array.setByte` / `setInt` / `setChar` 等专用方法，直接写进 Java 数组，Java 侧后续能看到改动。`.length`、for-each、`instanceof`、`getClass()` 对这类数组都照常可用；越界报 `ArrayIndexOutOfBoundsException: Index 5000 out of bounds for length 5000`，对象数组存入不兼容的类型报 `ArrayStoreException`，都是正常的脚本错误，不会闪退。
- 行为差异：这类大数组的元素读出来是装箱后的值（`byte[]` 读到 `byte`，打印结果与小数组相同）；`char[]`、`double[]`、`boolean[]`、`String[]` 以及 5000 元素的各种基本类型数组都已实测读写正确。4096 是固定阈值，没有做成可配置。
- 回归（同一轮）：`ROUND2 135/135`，`CASES 31/31`、`CALLBACK`、`DESTROY`、`SYNC`、`L3` 全部通过，崩溃缓冲区为空，进程存活。
- `is_instance`：类名首次出现时 `find_class` 并保存为全局引用，之后直接走 JNI `IsInstanceOf`，不再调用 Kotlin 的 `isInstance`。JNI 找不到的类名（脚本类等）仍走原来的 Kotlin 路径。`has_method` / `is_interface` / `is_assignable` 的结论按参数缓存，每个组合只问 Kotlin 一次。
- `has_static_method` + `call_static` 合并为 `call_static_if_present`，存在性检查和调用共用同一份已转换的实参。
- 顺带：`byte[]` / `short[]` 传进脚本后元素现在是 `byte` / `short` 类型（J-10 的延续），之前是 `int`。
- **实测结论：修复前后耗时基本没有变化。** 自检里新增了计时用例（毫秒，同一台机器）：

  | 用例 | 修复前 | 修复后 |
  |---|---|---|
  | 空循环 100000 次（对照） | 未测 | 37 |
  | `instanceof String` 100000 次 | 101 | 100 |
  | `catch` 不匹配再匹配 10000 次 | 355 | 323–362 |
  | `Math.max` 30000 次（Rust 内置） | 34 | 33–34 |
  | `String::valueOf` 方法引用 10000 次 | 未测 | 34 |
  | `Objects.isNull(obj)` 30000 次（跨桥静态调用） | 未测 | 410–554 |

  对照空循环后，一次 `instanceof` 本身只占约 0.6 微秒，所以类缓存省下的时间测不出来。这一项的改动只有代码路径变短的意义，没有可感知的性能收益。
- **跨桥静态调用慢的排查结论（2026-12-19，真机，`Objects.isNull(po)` 循环 90000 次）**：一次调用约 15 微秒，原因不是某一个热点，而是十几个各自零点几到一微秒的小步骤叠加。用硬件计数器逐段计时得到的大致分布：

  | 环节 | 单次耗时 |
  |---|---|
  | 循环其余部分（条件、自增、语句分发） | 约 0.6 微秒 |
  | 调用前的类名检查（其中 `java::is_class` 跨一次桥约占 2.8 微秒） | 约 4.6 微秒 |
  | 实参求值与路径解析 | 约 0.9 微秒 |
  | 实参转换（两个字符串、对象数组、`to_java`） | 约 2.8 微秒 |
  | 进入 Kotlin `callStatic`（`resolveClass` 约 1.0、`findMethod` 约 1.8、反射 `invoke` 约 1.0 微秒，其余为 JNI 过渡和装箱） | 约 5.2 微秒 |
  | 返回值转换 | 约 1.0 微秒 |

  JNI 单次基础操作只要 0.05–0.3 微秒，Kotlin 侧的类查找和方法查找都已有缓存，没有明显浪费；对照：脚本函数调用一次约 2 微秒，`Math.max`（Rust 内置）约 1.1 微秒。
- **据此做的优化**：`is_class` 先用 JNI `FindClass` 查找（带缓存），能直接找到的类名不再跨桥问 Kotlin；数组名、基本类型名、脚本类名等仍走原来的 Kotlin 路径。实测 `Objects.isNull(po)` 90000 次从 1583 毫秒降到 1183 毫秒，单次约 13 微秒，快了约四分之一。
- **排查中修掉的一个崩溃隐患**：`FindClass` 遇到 `int[]` 这样的类名不会抛异常，而是直接终止进程。`is_instance` 原先就会把类名原样交给 `FindClass`，现在类型名先转换成 JNI 接受的写法（`int[]` → `[I`，`String[]` → `[Ljava/lang/String;`），转换不了的不调用 `FindClass`。
- **没有做的**：剩余约 13 微秒分散在实参转换、Kotlin 侧查找与反射调用上，没有单点可改的地方。要再明显变快，需要把常用类的静态方法解析结果（`Method` 和参数转换方式）缓存在 Rust 侧、减少每次调用的字符串和数组创建，改动面较大，收益未验证。
- 回归：`CASES 31/31`、`CALLBACK 1/1`、`DESTROY 1/1`、`SYNC 1/1`、`L3 1/1`、`ROUND2 122/122`（连跑两遍），崩溃缓冲区为空，进程存活。

---

## 5. lib.rs / NativeBsh.kt（JNI 边界与会话生命周期）

### 🔴 L-1 ★ 会话销毁后其他线程的挂起帧导致 use-after-free
> ✅ **已修复**（2026-12-18）。实现：全局活跃句柄表，`nativeDestroy` 先摘牌；`Session` 增加 `destroyed` / `active_entries`，所有 JNI 入口改用 `SessionGuard`（校验句柄、登记入口、保存并恢复 `CURRENT_SESSION`）。销毁时仍有线程在执行则只标记、由最后一个退出的入口释放内存，句柄在挂起期间不会被复用；`nativeResume` 对已销毁会话丢弃残留帧，脚本在下一条语句 / 调用处以 `interpreter session closed` 停止；`nativeSuspend` 对已销毁会话不放行闸门。
>
> **真机验证**（2026-12-18，debug APK）：`SubclassProbe` 新增 `fix-l1-destroy-while-blocked` 用例——脚本线程 `Thread.sleep(2500)` 期间另一线程销毁会话。结果 `DESTROY PASS (1/1)`：进程存活，脚本线程正常结束且返回码 2，错误为 `EvalError: interpreter session closed`，`AFTER_SLEEP` 未输出；带旧句柄的调用被拒绝；紧接着新建的会话正常输出 `42`。既有回归 `CASES PASS (31/31)`、`CALLBACK PASS (1/1)` 无退化。
**位置**：lib.rs:179/218/277/333/397/437/491（`set_current_session` 调用后从不复位）、548（`nativeDestroy` 只清当前线程的 `SUSPENDED`）、595-614（`nativeResume` 直接解引用句柄）
**触发路径**（已对照 JavaBridge.kt:207、1145 确认）：
1. 线程 A 执行脚本，调用 `Thread.sleep` / 网络 / `ui(...)` → `releaseGate()` → `nativeSuspend` 把 A 的帧摘到 A 线程的 `SUSPENDED` 栈，释放闸门。
2. 宿主在另一个线程调用 `BshEngine.close()` → `nativeDestroy` 释放 `Session`。它只能清销毁线程的 `SUSPENDED`，A 线程栈里的帧还在。
3. 阻塞返回，A 调 `reacquireGate(hold)` → `nativeResume()` → `current_session()` 仍是旧句柄 → 解引用已释放内存。

句柄是 `Box::into_raw` 的裸地址，新会话很可能复用同一地址，旧帧还会被接到新会话上。
**建议**：
- 每个 JNI 入口保存 / 恢复 `CURRENT_SESSION`。
- 给 `Session` 分配单调递增 `id`，`ThreadFrames` 存 id；全局维护活跃 id 集合，`nativeDestroy` 注销，`nativeResume` / `nativeSuspend` 先查 id 是否活跃。

### 🟡 L-2 panic 后会话状态未复位
**位置**：interp.rs:1331-1345（`run_file`）；lib.rs:198-202
`this_stack.push` → `exec_list` → `pop()` 没有 Drop 守卫；panic 后 `this_stack`、`depth`、`scopes`、`loading` 都可能残留。`depth` 每次泄漏最多 500，`loading` 残留会让类加载误报循环依赖。
**建议**：`Err(_)` 分支调用 `session.reset_after_panic()`。

> ✅ **已修复**（2026-12-19）。`Session` 新增 `reset_after_panic`（interp.rs）：作用域栈只保留顶层全局作用域，清空 `scope_floors` / `this_stack` / `class_stack` / `loading`，`depth` / `run_depth` / `global_floor` 归零。lib.rs 里 5 个会执行脚本的入口（eval、lambda 回调、脚本对象回调、子类回调、按名调用函数）在 `catch_unwind` 的 `Err(_)` 分支调用它；`nativeSetGlobal` / `nativeDefineFunction` 不执行脚本，未改。
> **需知**：
> - panic 发生在挂起期间别的线程摘走的帧上时，那些帧不在会话里，不受影响。
> - 只复位执行状态，不清 `package` / `source_path` / `loaded`，下一次 eval 本来就会重设它们。
> **验证程度**：只做了编译检查并随 debug 包安装到真机跑全量回归（无退化），但没有触发过真实 panic，`reset_after_panic` 的复位效果本身未实测。

### 🟡 L-3 挂起时未保存「本次文件」的运行状态
**位置**：interp.rs:1179-1217
只摘了 scopes / this_stack / class_stack 等，`package`、`source_path`、`script_root`、`loaded`、`loading`、`pending_out` 留在会话里。线程 A 挂起期间线程 B 跑另一个 `package` 的脚本会覆盖它们。
**建议**：一并放进 `ThreadFrames`。

> **已修复**（2026-12-19）：`package`、`source_path`、`script_root`、`loaded`、`loading`、`pending_out` 随调用帧一起在挂起时摘出、恢复时接回。`pending_out` 在恢复时是「本线程挂起前的输出 + 挂起期间别的线程写进会话缓冲的输出」，不能直接覆盖，否则 UI 线程回调里的 `print` 会丢（第一版就因此让 `fix-d1-sync-ui` 输出少了 `in-ui`，已改正）。
>
> **真机验证**（debug 自检广播）：新增 `fix-l3-suspend-file-state`——线程 A 执行 `package java.util; Thread.sleep(1500); print(... Objects.isNull(null));`，挂起期间线程 B 在同一会话执行 `package foo.bar; print("B-ran");`；A 恢复后仍按 `java.util` 解析 `Objects`，输出 `A-resolved true`，两个线程返回码均为 0。`loaded` / `loading` 的隔离依赖按类加载的脚本文件，真机没有单独构造。全量回归结果见 J-10 的验证记录。

### 🟡 L-4 `nativeResume` 静默吞掉恢复失败
**位置**：lib.rs:611-614。帧已从 `SUSPENDED` 取出又被丢弃，脚本后续报「未定义变量」却没有任何日志。

> **已修复**：找不到配对的挂起帧时，用 `Log.e("rbsh", "interpreter resume: no suspended frames for session <handle>")` 记日志后返回。
>
> **真机验证**（2026-12-19，debug 自检广播）：宿主对象 `ResumeProbe.poke()` 在脚本线程上直接调一次 `nativeResume()`（此时会话没有挂起帧），脚本正常输出 `resumed`、返回码 0；logcat 出现上述日志；全量回归 `ROUND2 102/102`，崩溃缓冲区为空，进程存活。

### 🔵 L-5 每次 eval 都写一条 `Log.e("[timing] ...")`
**位置**：interp.rs:1336-1345。无条件以 error 级别写 logcat。建议改为 debug 开关。

> **已修复**（2026-12-19）：新增宿主开关 `NativeBsh.timingLog`（默认 `false`），只有打开时每次 eval 才写 `[timing]` 日志。
>
> **真机验证**（debug 自检广播）：自检期间只在打开开关的那一次 eval（`fix-l5-timing-switch`）前后写日志；整轮自检跑完后 logcat 里 `[timing]` 只有 1 条（修复前同样一轮是 195 条）。其余回归全部通过，崩溃缓冲区为空，进程存活。

### 🔵 L-6 四个回调入口重复的参数数组转换
**位置**：lib.rs:220-230、283-293、344-354、497-507。可抽成 `read_args`；`nativeSetGlobal` / `nativeDefineFunction` 的错误原因被丢弃，也不回调 `onError`。

> **已修复**（2026-12-19）：
> - 五处实参数组转换（`nativeLambdaCall`、`nativeScriptCall`、`nativeSubclassCall`、`nativeCallFunction`）统一抽成 `read_args`。
> - `nativeSetGlobal` / `nativeDefineFunction` 失败时，错误原因（含变量名 / 函数名）同时回调宿主 `onError` 并写 logcat；panic 也一样回报，不再只返回非 0 返回码。
> - **顺带修复**：写用例时发现 `from_java` 没有递归深度上限，宿主把自引用数组交给脚本会一路递归到 Java 栈溢出（实测报 `StackOverflowError`，未崩溃）。已按 `to_java` 的做法加上限 64，超限返回 `array nesting too deep or self-referencing array`。
>
> **真机验证**（debug 自检广播）：`fix-l6-setglobal-error` 把自引用数组传给 `setGlobal`，返回 2，`onError` 收到 `setGlobal("badArr") failed: array nesting too deep or self-referencing array`。回调参数转换的改动由既有的 `CALLBACK 1/1`、`ROUND2 106/106` 覆盖；`nativeDefineFunction` 的失败路径没有实测（宿主传入合法值时不会失败）。

---

## 6. 验证清单

| 编号 | 复现脚本 / 步骤 | 预期现象 |
|---|---|---|
| I-1 | `int n=1; inc=()->n=n+1; inc(); inc(); print(n);` | 输出 1（Java 为 3） |
| I-2 | `int[] a={0,0,0}; int i=0; a[i++]++; print(i);` | i 为 2（Java 为 1） |
| I-3 | `print("😀".length());` | 1（Java 为 2） |
| T-2 | `int x; while(true){x=1;break;} print(x);` | 报 might not have been initialized |
| P-1 | `int a[] = new int[2];` | 报 expected Semi |
| P-3 | `String s = "\uD83D\uDE00";` | 报 Illegal unicode escape |
| P-4 | `print("\101");` | 输出 4 个字符 |
| P-5 | `long x = -9223372036854775808L;` | 报 Illegal integer |
| J-1 | `String[] a = new String[600]; Arrays.asList(a);` | local reference table overflow |
| L-1 | 脚本线程 `Thread.sleep(5000)` 期间另一线程 `engine.close()` | sleep 返回后崩溃 |
| L-2 | 连续多次触发 panic 后观察调用深度 | 若干次后报 call depth exceeded |

说明：本次审查在手机环境中进行，没有 Rust 工具链和 Android 设备，以上结论均来自逐行读源码；每条给出的触发脚本建议在交叉编译环境中实际跑一遍再修。
