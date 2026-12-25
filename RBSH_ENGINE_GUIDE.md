# rbsh 引擎使用清单（交付给其他项目）

> 依据：本仓库 `native/rbsh`（Rust）+ `app/src/main/java/me/lengyu/rbsh/engine`（Kotlin/JNI 桥）的**实际代码行为**整理。
> 文中「实测」指在真机 V2166BA / Android 14（API 34）上跑过；未实测的会明确标注。
> 版本：0.1.0（2026-11-11）。

---

## 目录

1. [一分钟总览](#0-一分钟总览)
2. [支持什么，不支持什么](#1-支持什么不支持什么)
3. [特性和新功能](#2-特性和新功能)
4. [引擎缺陷](#3-引擎缺陷)
5. [实现思路](#4-实现思路)
6. [建桥怎么建（按 Java 说）](#5-建桥怎么建按-java-说)
7. [package 特性：把脚本拆成多个 `.java` 文件](#6-package-特性把脚本拆成多个-java-文件)
8. [适配清单：必须注意的地方](#7-适配清单必须注意的地方)
9. [其他重要内容（构建 / 实测 / 接入 / 验证 / 风险）](#8-其他重要内容)

---

## 0. 一分钟总览

| 项目 | 事实 |
|---|---|
| 本质 | 用 Rust 写的、BeanShell 风格的**嵌入式脚本解释器**，不是独立进程，也不是编译器 |
| 产物 | `librbsh.so`（arm64-v8a / x86_64）+ 一层 Java/Kotlin 桥（`JavaBridge`）+ 门面（`BshEngine`） |
| 语法 | **Java 21 子集**（含 lambda、record、sealed、switch 模式匹配、文本块等），语义是动态解释 |
| 类库 | 没有类白名单，全部经 `resolveClass` 动态解析（类缓存 → 数组/基本类型 → `Class.forName` → 嵌套类 `$` → 31 个兜底包）；APK classpath 上的类都能用 |
| 会话 | 一个 `BshEngine` 实例 = 一个长期会话，多次 `eval` 之间变量/函数/脚本类都保留 |
| 线程 | 同一会话**串行**执行（`ReentrantLock` 闸门），可从任意线程调用，但不要放主线程跑长脚本 |
| 脚本类 | 解释器内部类型，**不是真正的 JVM 类**（不能 `Class.forName`、反射看不到、不能作为 Java 方法的形参类型） |
| 错误 | `eval` 返回非 0；错误文本走 `BshHost.onError`，不向宿主抛 Java 异常 |
| 包名约束 | Rust 侧硬编码 `me/lengyu/rbsh/engine/JavaBridge` 与 `Java_me_lengyu_rbsh_engine_NativeBsh_*`，不改 Rust 就必须沿用该包名 |

最小接入代码：

```java
BshEngine engine = BshEngine.Companion.create(new BshHost() {
    @Override public void onOutput(String text) { Log.i("bsh", text); }
    @Override public void onError(String text)  { Log.e("bsh", text); }
    @Override public void onResult(String text) { Log.i("bsh", "=> " + text); }
});
int code = engine.eval("int a = 1 + 2; print(a);", null, null);
engine.close();
```

---

## 1. 支持什么，不支持什么

### 1.1 词法层

| 支持 | 说明 |
|---|---|
| `//`、`/* */` | 常规注释 |
| 数字字面量 | `123`（→ `int`/i32）、`123L`、`1.5`（→ `double`/f64）、`1.5f`（→ `float`/f32）、`0x1F`、`0b1010`；十进制 `int` 字面量超过 `2147483647` 报 `Parse error: integer number too large`（`-2147483648` 是合法特例，`long` 要写 `2147483648L`）。数字分隔符 `_` 与 Java 规则一致：只能夹在两个数字之间，`1_000`、`0x1_F`、`0b1_0`、`1_0.5_5` 合法，`1000_`、`0x_1`、`1__0`、`1_.0`、`1_e2` 报 `Parse error at line N col M: Underscore must be between digits` |
| `char` 字面量 | `'a'`、`'\n'`、`'\uD800'`（孤立代理项也合法），`char` 是独立类型，不是 int |
| 字符串 | 普通字符串 + 文本块 `""" ... """`（Java 15） |
| 转义 | Java 常规转义（`\n \t \\ \" \' \uXXXX` 等） |

### 1.2 语句

| 语法 | 状态 | 备注 |
|---|---|---|
| `Type x = expr;`（含多声明符） | ✅ | 基本类型与引用类型都行 |
| `var x = expr;` | ✅ | Java 10 风格，类型由右值推断 |
| `if / else if / else` | ✅ | |
| `while` / `do ... while` | ✅ | |
| 经典 `for` | ✅ | 初始化/条件/迭代表达式 |
| 增强 `for (T x : iterable)` | ✅ | 支持 Java 数组、`Iterable`，以及脚本对象上的 `iterator()`；与 Java 一致，**String 不可迭代**（`for (char c : "abc")` 类型检查与运行时都报 `for-each not applicable to expression type: java.lang.String`） |
| `switch` 语句（冒号 / 箭头） | ✅ | int、String、enum 常量、`case null`。箭头右侧必须是表达式、块或 `throw`，与 Java 一致：`case 1 -> ;` 报 `unexpected statement in case: expected an expression, block or throw statement after '->'`（空语句只能用于冒号形式，`case 1: ;` 合法） |
| `switch` 表达式 + `yield` | ✅ | Java 14；`yield` 只给 switch 表达式供值，写在 switch **语句**里报 `yield only allowed in a switch expression`，不静默丢弃 |
| `switch` 模式匹配 + `when` 守卫 | ✅ | Java 21 子集 |
| `try / catch / finally` | ✅ | multi-catch `catch (A \| B e)` 也支持 |
| try-with-resources | ✅ | 含 Java 9 的「纯资源 try」；资源变量的类型由初始化表达式推断并参与类型检查，作用域覆盖 body / catch / finally |
| `throw` | ✅ | 只能抛 Java `Throwable` 或脚本里继承它的异常 |
| `return` / `break` / `continue` / 标签 | ✅ | 支持 `label:` + `break label` / `continue label` |
| `assert cond : msg` | ✅ | 失败时报告 `java.lang.AssertionError: msg` |
| `synchronized (x) { ... }` | ✅ | 真实 JVM 监视器：对持有 Java 对象身份的值（Java 对象、类字面量）执行 `MonitorEnter` / `MonitorExit`，可重入、所有出口（含 `return` / 异常）都释放；`Thread.holdsLock(x)` 为 true。null 锁抛 `NullPointerException`，基本类型锁报 `unexpected type ... cannot be used as a monitor`。字符串 / 装箱基本值 / 脚本对象每次跨桥都会新建对象、没有稳定身份，这类锁退化为顺序执行，互斥只靠会话闸门——**只在单会话内有效，且 `to_java` 之后与 Java 侧的锁不是同一把**（见 7.3 #28s）。`MonitorExit` 失败不再被吞：块内正常结束时直接报错，块内已出错时以原错误为主并附注退出失败——两种情况都会说明监视器仍被本线程占着 |
| `package a.b;` | ✅ | 有实际语义，见第 6 节 |
| `import a.b.C;` / `import a.b.*;` / `import static ...` | ✅ | 决定简单名解析 |
| `module-info` | ⚠️ 解析后忽略 | 不报错，直接当空语句，Android 上没有模块语义 |

### 1.3 类型与声明

| 语法 | 状态 | 备注 |
|---|---|---|
| 顶层无类型函数 `foo(a, b) { ... }` | ✅ | BeanShell 风格，参数无类型，天然重载/动态 |
| Java 风格方法 `int f(int a) { ... }` | ✅ | 可写返回类型、参数类型，也可重载 |
| `class` / `interface` / `enum` | ✅ | 可嵌套；`implements` 可列 Java 接口；`extends` **只能是脚本类**（接口可 `extends` Java 接口）。`class X extends JavaClass` 会在定义时直接报错。接口与 `@interface` 不允许初始化块：`static { }` 和裸 `{ }` 都报 `initializer block not allowed in interface`（对标 Java） |
| `record` | ✅ | 含紧凑构造器、`record` 解构模式；`hashCode` 与 Java 完全一致：`31*h + 组件哈希` 按 int 32 位回绕；`long` / `double` 组件取 `(int)(bits ^ bits>>>32)`，`float` / `double` 的 NaN 先归一（`0x7fc00000` / `0x7ff8000000000000`） |
| `@interface` | ✅ 声明可解析 | **注解不保留**：运行期拿不到，`@Retention` 之类的元注解也无实际效果 |
| `sealed` / `non-sealed` / `permits` | ✅ | 解析阶段做合法性校验（未声明、非直接子类型、子类型未标 final/sealed/non-sealed 都会报错）；校验递归覆盖嵌套类型（`Outer.Inner`），不只顶层类 |
| 泛型类/方法、`<T extends X>`、通配符 `? extends/super` | ✅ 语法 + 有限检查 | 运行期擦除，类型检查只对「可确定」的部分报错；非静态内部类可引用外层的类型参数，静态嵌套类 / 嵌套 record / 嵌套接口看不到外层类型参数。声明位置的 `<`、`>>`、`>>>` 与比较/移位运算的歧义按 Java 的方式消解：`boolean b = a < b >> c > 0;`、`a >>> 2` 是表达式，`List<List<String>> x` 是泛型声明。两者的 token 序列完全相同时（如漏写一个 `>` 的 `List<String> bad = null;`）按表达式解析，错误从 `Parse error` 变成 `EvalError` |
| `static` / `final` / `abstract` / `default` 方法 | ✅ | `default` 接口方法可被重写 |
| 构造器（含重载） | ✅ | `new Foo(...)` 按参数选构造器 |
| varargs | ✅ | |
| 泛型数组、二维数组 | ✅ | `new int[3][4]`、`new String[]{"a"}` |

### 1.4 表达式与运算

| 类别 | 支持 |
|---|---|
| 算术 | `+ - * / %`，`++` / `--`（前缀、后缀），`+= -= *= /= %=` |
| 比较 | `== != < <= > >=` |
| 逻辑 | `&& \|\| !`（短路） |
| 位运算 | `& \| ^ ~ << >> >>>` 及对应复合赋值 |
| 三目 | `cond ? a : b` |
| 字符串 | `+` 拼接、`String.format` / `String.join` / `formatted` |
| 类型 | `instanceof`（含 `instanceof Foo f` 绑定）、`(Type) x` 强转 |
| 成员 | `obj.field`、`obj.method()`、`Class.staticXxx`、`arr[i]` |
| lambda | `(a, b) -> expr`、`x -> { ... }` |
| 方法引用 | `String::valueOf`、`list::add`、`Foo::new` |
| 对象创建 | `new Foo(...)`、`new int[n]`、`new int[]{...}` |

### 1.5 Java 互操作

| 能力 | 说明 |
|---|---|
| 任意类加载 | 走 `resolveClass`（缓存 → `Class.forName` → 兜底包），能访问 APK classpath + bootclasspath 上的类；无白名单 |
| 简单名兜底 | 未 import 的简单名会依次尝试 31 个常用包（见 2.2） |
| 实例/静态方法 | 反射调用，支持重载选择、自动装箱/拆箱、基本类型拓宽、varargs |
| 字段 | 读/写实例字段、静态字段 |
| 脚本类反射 | `B.class.getField("x")` 是**非 Declared** 语义：沿 `extends` 链查找，返回声明该字段的类（`getDeclaringClass()` 是父类）；`getDeclaredField` 只看当前类，与 Java 一致；找不到抛 `NoSuchFieldException` 并列出可用字段（含继承来的） |
| 数组 | Java 数组 ↔ 脚本数组互通，但**按值拷贝**：脚本数组传给 Java 后，Java 内的修改不会回写脚本；反之亦然。要共享修改就把结果作为返回值带回来。跨桥时按组件类型生成真实数组（`int[][]` 就是 `[[I`、`String[]` 就是 `[Ljava.lang.String;`），能直接匹配 `f(int[][])` / `String.join(sep, String...)` 这类签名；组件类型解析不出（脚本类、来源不明）时退化成 `Object[]` |
| 集合遍历 | `Iterable`、数组都能用于增强 for；`List/Map/Set` 直接可用；String 不可迭代（与 Java 一致） |
| lambda → Java | 脚本 lambda 自动生成实现目标**函数式接口**的 `Proxy`（不能代理抽象类）。lambda 经 Java 容器取回后（如 `list.get(0)`）仍是脚本闭包，调用方法时按**方法名 + 参数个数**匹配接口：脚本里定义的接口直接执行；`Runnable`、`Callable`、`Comparator`、`java.util.function.*` 等常见函数式接口自动适配；其他第三方接口需要强转，如 `((MyCallback) list.get(0)).run()`。这与 Java 不同（Java 要求 `List<IntSupplier>` 才能直接调），因为引擎不跟踪泛型实参 |
| 脚本对象 → Java | 默认是 `ScriptHandle` 标记对象，Java 侧不能直接当接口用；`this.getInterface(XxxInterface.class)` 才会生成接口代理（`equals/hashCode/toString` 回调脚本） |
| 异常 | Java 异常可被 `catch (Exception e)` 捕获，`e.getMessage()`、`e.toString()` 可用 |
| `Class.forName(String)` | 特殊处理：用桥所在 ClassLoader，不依赖调用者敏感 API |

### 1.6 明确不支持 / 不完整（重点）

| 项 | 实际行为 |
|---|---|
| 真 JVM 类 | 脚本 `class Foo {}` 不会生成字节码，`Class.forName("Foo")` 找不到；不能作为泛型实参、不能给 `Array.newInstance` 当组件类型 |
| `class X extends JavaClass` | 脚本对象不是 JVM 实例，继承 Java 类会让 `super()`、`instanceof`、传参全部失效，因此**定义时直接报错**。要复用 Java 行为请用组合（持有一个 Java 对象）或 `implements` 接口 + `this.getInterface(...)` |
| `module-info` | 解析后丢弃，不提供模块隔离 |
| 字符串模板 `STR."..."` | 不支持（Java 21 预览特性） |
| 未命名变量 `_`（Java 22） | 不支持 |
| 隐式类 / 实例 `main`（Java 21 预览） | 不支持，脚本是「顶层语句流」 |
| 注解运行期反射 | 注解只被解析跳过，不留存 |
| 匿名内部类 `new Runnable() { ... }` | ✅ 已实测 | 接口、脚本抽象类、非 final 的 Java 类（抽象或具体均可，可带构造器实参）都能用。继承 Java 类时宿主会在运行期生成真实子类（类名形如 `rbsh.gen.S…`），实例可以交给 Java API，由 Java 回调脚本方法；`super.m()` 调用 Java 父类的方法。细节和未验证的部分见 7.3 #26 |
| `synchronized` 语义 | 持有 Java 对象身份时是真实 JVM 监视器（可重入、异常也释放）；字符串/装箱值/脚本对象锁退化为顺序执行 |
| 编译期常量 | 没有常量折叠，`final` 只是修饰；因此 `case` 标签允许写变量（运行期比较），不要按 Java 的「必须常量」理解 |
| 泛型真实性 | 全部擦除；`List<String>` 和 `List<Integer>` 运行期无区别 |
| 调试 | 无断点/单步；解析错误带行号和列号（`Parse error at line N col M: ...`），运行期错误带行号 + 消息文本。行号按 Java 规则计数，LF、CRLF、裸 CR 都算换行 |
| 沙箱 | 无任何安全限制，脚本可反射访问应用内任意类 |

---

## 2. 特性和新功能

### 2.1 跨桥优化（性能核心）

历史痛点是「每个运算都要过一次 JNI」。现在做了三件事：

1. **纯静态方法下沉 Rust**：`System.currentTimeMillis/nanoTime/arraycopy`、`Math.*`、`Integer/Long.parseInt/toHexString/toBinaryString/toOctalString/toString`、`String.valueOf` 等在 `java::builtin_static` 里直接算，**完全不过桥**。
   - 与之配套 `java::is_pure_static()` 做判定，集合与实现严格一致，避免「判定能走快路径、实际又回桥」。
   - 快路径只在这一条成立时启用：名字的解析结果**正好是内建类本身**（`java.lang.Math` 等）。同名脚本类、`import com.foo.Math;`、`com.foo.Math.sqrt` 这类全名、以及 `import com.foo.*;` 引入的同名类都会拒绝快路径，退回反射以保证语义不变；通配符判定结果按简单名缓存，导入变化时清空，热循环里不重复探测。
2. **stdout 攒批**：不再每次 `print` 回调一次宿主。缓冲到 8KB 或距上次冲刷 ≥100ms 才 `onOutput` 一次；每条顶层语句结束、脚本结束、报错前都会冲刷。
3. **类名解析缓存**：`Session.resolved_names` 缓存「简单名 → 全名」，`import` 时整体清空。

真机实测（V2166BA，`while (System.currentTimeMillis()-start<1000) n++;`）：

| 版本 | 循环次数/秒 |
|---|---|
| 优化前 | 84,613 |
| 优化后 | **1,491,462**（≈17.6×） |
| 同机纯脚本空循环 | ≈2,270,000 |

循环内 1000 次 `print` 总耗时 2ms（跨桥次数从 1000 降到约 1）。

### 2.2 简单名兜底包（31 个）

`JavaBridge.resolveClass` 的查找顺序：

1. 内置 `classCache`（含「未找到」负缓存）；
2. 数组名 `Foo[]`；
3. 基本类型名 → 包装类；
4. `Class.forName(name)`；
5. 逐级把最后一个 `.` 换成 `$`（嵌套类，如 `Map.Entry` → `Map$Entry`）；
6. 依次尝试下列包前缀。

```
java.lang, java.util, java.io, java.text, java.math,
java.lang.reflect, java.util.regex, java.util.concurrent,
java.util.concurrent.atomic, java.util.concurrent.locks,
java.util.function, java.util.stream, java.time, java.time.format,
java.nio, java.nio.charset, java.nio.file, java.util.zip,
java.net, java.security, javax.crypto,
android.os, android.util, android.content, android.text, android.view,
android.widget, android.graphics, android.net,
android.database, android.database.sqlite
```

因此 `SimpleDateFormat`、`AtomicInteger`、`Pattern`、`Toast`、`Log`、`Uri`、
`Array`、`Method`、`Field`、`Constructor`、`Modifier`、`Proxy` 这类名字不写 import 也能直接用。
**注意**：你自己的应用包（如 `me.lengyu.rbsh`）不在列表里，`R.string.app_name` 必须 import 或写全名。

### 2.3 输出与结果回调

| 写法 | 行为 |
|---|---|
| `print(x)` | 输出 `x` 的字符串形式 + **换行**（引擎内建函数） |
| `println(x)` | 同上，换行 |
| `System.out.print(x)` | 不换行（Java 语义） |
| `System.out.println(x)` | 换行 |
| `System.err.print/println` | 立即走 `onError`（不攒批、先冲 stdout），**不自动换行**，换行由 `println` 自己带 |
| 最后一条顶层表达式语句 | 以字符串形式走 `onResult`（如 `1+2` → `"3"`） |

### 2.4 脚本类（解释器内类型）

- `class Foo { int x; int get() { return x; } }` 在解释器里有自己的类表（`Outer$Inner` 形式登记嵌套类）。
- 支持继承、接口、字段/方法、构造器、`this` / `super`、静态成员、重写、`instanceof`。
- 构造顺序与 JLS 一致：每层依次是 `super()` → 本层字段初始化与实例块 → 本层构造器 body，所以 `class A { A() { x = 5; } int x; } class B extends A { int y = x; }` 里 `new B().y == 5`；`this(...)` 委托的构造器不会再重复初始化字段。
- 构造器选择是「沿继承链向上找」的宽松语义（Java 里构造器不继承）：`super(...)` / `this(...)` / `new C(...)` 都可能命中**越过中间层**的祖先构造器。此时中间层没有 body 可执行，按「编译器合成的默认构造器」处理——它们的字段初始化与实例块由 `init_skipped_fields` 在祖先构造器返回后、子层之前按父 → 子顺序补一次，既不会漏也不会重复（见 7.3 #28t）。
- 脚本对象传给 Java 时包装成 `ScriptHandle` **标记对象**（不是接口代理）：Java 容器对它的 `equals/hashCode/toString` 会回调脚本方法，避免退化成引用比较；需要真的实现某接口时用 `this.getInterface(SomeInterface.class)` 生成 `Proxy`。
- 但**无法**：`Class.forName`、`getClass()` 拿到真 Class、作为 `T` 传给需要真 Class 的 API。

### 2.5 宿主注入（给「其他项目」的集成点）

```java
engine.setGlobal("token", "abc");          // 脚本里直接 token
engine.setGlobal("ctx", activity);         // 直接注入对象
engine.defineFunction("log", receiver, "log"); // 脚本里直接 log("x")
engine.hasFunction("log");                 // true
Object r = engine.callFunction("add", 1, 2);   // 直接调脚本顶层函数
```

宿主注入函数的调用失败时，错误文本会带上脚本侧函数名：`host function log failed: java.lang.IllegalArgumentException: ...`。Java 侧方法名可能和脚本名不同（`defineFunction("log", receiver, "writeLog")`），排查看前半段定位注入点、后半段定位 Java 方法。

### 2.6 已验证的类库覆盖（真机实测通过）

- 集合：`ArrayList / HashMap / HashSet / LinkedList / ArrayDeque / PriorityQueue / TreeMap`
- 工具：`Arrays`（sort/toString/copyOf/asList）、`Collections`（sort/max）、`Objects`、`Optional`
- 字符串：`String.format / join / repeat / isBlank / strip`、`StringBuilder`
- 数值：`Random`、`Math`、`BigInteger`、`BigDecimal`
- 时间：`Date / SimpleDateFormat / Calendar`、`java.time.LocalDate / LocalDateTime`
- 正则：`Pattern / Matcher`
- 文件：`java.io.File`；加密：`java.security / javax.crypto`（API 存在性取决于系统）
- 并发：`AtomicInteger`、`Thread`
- 反射：`Class.forName(...).getMethods()`
- 流与 lambda：`stream().mapToInt().sum()`、`Collectors.joining`、`Comparator.comparing`、`List.of / Map.of / Set.of`、`Optional.map`、`forEach`

### 2.7 for 循环快路径与 lambda 捕获语义（2026-12-25）

实现（`interp.rs`）：

- classic for 不再每轮复制作用域帧：循环变量是整个循环共用的一个变量（Java 语义），循环体对它的赋值**跨轮持久**；
- for-each 整个循环复用一个元素变量帧，每轮只覆盖值；
- 闭包（lambda / 匿名类 / 脚本类实例方法）创建时把**进行中循环的变量当前值**收进一个私有快照帧加到捕获链最内层：lambda 拿到的是**创建那一刻**的值，跨轮修改对它不可见。

语义约定（与 Java 对照）：

| 代码 | 行为 | Java 对照 |
|---|---|---|
| `for (int k = 0; k < 10; k = k + 2) { k = k + 5; }` | 体内赋值持久，循环 2 轮结束 | 一致（旧实现体内赋值写进每轮副本被丢弃，循环 5 轮） |
| `for (int i...) { rs.add(() -> i); }` | lambda 捕获创建那一刻的 `i` | Java 禁止捕获被修改的变量；这里取「写 lambda 时看到的值」的直觉 |
| 循环体内 `b--` 之后同一轮再创建 lambda | 捕获的是 `b--` 之后的值 | —（快照在创建时点取值） |

真机实测（V2166BA）：for 循环赋值体 100 万次 1202ms → 670ms；数组读写 200 万次 1728ms → 1168ms。回归 48 条用例全部通过（n11 最后一条预期按新语义更新：`ab=0,10 / ab=1,9`）。

**追加（同日）**：`String.valueOf` 下沉进 `builtin_static`（此前文档 2.1 写它已下沉，实际没有，本轮补上）。按实参类型对应 Java 重载（byte/short 拓宽 int、float/double 走 `Float.toString`/`Double.toString` 实现、char 代理项原样保留、全 char 的 `char[]` 数组也在 Rust 内完成）；对象 / 脚本类实例 / 混合数组返回 None 交给反射路径。真机：纯 `valueOf` 调用 10 万次 118ms（旧反射路径约 18µs/次）；`String.valueOf` + `length` 组合 10 万次 183ms → 19ms。回归 49 条全部通过。

**追加（同日）**：`fast_instance` 新增三条直调 JNI 快路径：`StringBuilder.length()`、Java String 对象的 `length()` / `charAt(int)`（脚本内的 `Value::Str` 本来就走 Rust 原生实现，这条只影响 `new String(...)`、从 Java 容器取出等以 `Value::Obj` 形态持有的字符串）。charAt 越界不在 Rust 预检，让 JVM 抛原本的 `StringIndexOutOfBoundsException`（实测错误文案一致）。真机：`sb.length()` 10 万次 200ms、String 对象 `charAt` 10 万次 127ms（旧桥路径约 18µs/次）。回归 50 条全部通过。

**追加（同日）**：整数读改写融合（`interp.rs`）。真机分解显示瓶颈不在变量查找（槽位扫描已哈希化，无可测收益），而在 OpAssign / IncDec / `x = x + e` 各自独立走「读查找 + 算 + 写查找」的路径。新增 `var_slot_value`（一次帧查找拿当前值与声明类型）+ 三条融合快路径：`x op= e`（binary 复用 + `narrow_numeric` 收口 + 直写槽位，与通用路径先 narrow 再 coerce 的结果一致）、`x++`/`x--`（Int/Long 直写，Byte/Short/Char/Bool 走通用路径）、`x = x + e`（同款，Java 求值顺序不变）。中间版本验证过两个教训：写入统一走 assign_with 比直写慢约 100ns（收口对 Int/Long 是恒等，直写安全）；辅助方法里多做声明类型读取反而拖慢 IncDec。真机（百万轮）：`j++` 488→380ms、`j += 1` 637→433ms、`j = j + 1` 460→400ms、for 空循环 415→330ms、for 赋值体 1202→544ms。回归 52 条（含 `++` 返回值、溢出回绕、`+= 0.5` 窄化、`z = z * (z = 3)` 求值顺序、byte/short/char 路径）全部通过。

**追加（同日）**：Java 容器组合调用优化（`java.rs`）。真机分解显示 Map 无快路径（11~13µs/次）、List 每次调用还要做 JNI `IsInstanceOf` 类判定。两项改动：① `FastIds` 新增 `java/util/Map` 与 `put`/`get`/`size` 方法 ID，Map 分支进 `fast_instance`（null 键 / null 值落回反射路径）；② `ObjInner` 增加 `fast_cls` 位缓存（对象的 Java 类不变，判定一次终身有效），`fast_instance` 不再每次跨 JNI 做 `IsInstanceOf`。真机（10 万次）：`HashMap.put` 1130→245ms、`HashMap.get` 1316→406ms、`sb.append` 166→156ms、`list.add+get` 557→496ms。回归 55 条（含 Map 装箱键值、null 键值、覆盖返回旧值、数组作为值）全部通过。

---

## 3. 引擎缺陷（用之前必须知道）

### 3.1 架构性缺陷

| 缺陷 | 影响 | 规避 |
|---|---|---|
| 解释执行，无字节码 | 同样逻辑比 Kotlin/Java 慢 1~2 个数量级 | 热点循环尽量纯脚本运算；把重活交给注入的 Java 方法 |
| 每次 Java 调用仍是一次 JNI + 反射 | 循环里频繁调 Java API 会明显掉速 | 批量、下沉、缓存结果；避免在百万次循环里调 `System.currentTimeMillis()`（已内联的除外） |
| 脚本类不是真 Class | 不能用 `Class.forName`、泛型实参、注解、序列化框架 | 需要真类型时在 Java 侧定义类，脚本只负责调用 |
| 泛型擦除 + 有限类型检查 | 错类型可能到运行期才炸 | 关键接口在 Java 侧做类型边界 |
| 单会话串行 | 同一 `BshEngine` 不能真并行 | 每个并发任务建独立 engine（注意内存），或串行排队 |
| `Thread.sleep` / `ui()` 会放开闸门 | 阻塞期间别的线程可进入同一会话；本线程的调用帧已被摘下，局部变量不会交错，但**顶层全局变量是共享的**，恢复后读到别的线程写入的值 | 不要跨线程共享同一 engine 的可变状态；阻塞前后不要依赖全局变量的值不变 |
| `MAX_DEPTH = 500` | 深递归直接 `StackOverflowError`（脚本可捕获） | 改迭代；需要更深只能改 Rust 重编 |
| 每层递归占原生栈大 | 需要 16MB 线程栈，`BshEngine` 已自带 worker | 不要自己在 1MB 协程线程里直接调 `NativeBsh` |
| 输出攒批 | stdout 可能延迟到 8KB / 100ms / 上层语句结束才送达；`onError` 前会先冲刷 stdout，顺序有保证 | 需要实时逐行日志就自己减小脚本输出或接受延迟；不要用输出做同步信号 |
| 监视器覆盖不全 | 字符串/装箱值/脚本对象没有稳定 Java 身份，`synchronized` 对它们不进 JVM 监视器，只靠会话闸门串行（见 28s）。两层缺口：① 脚本对象锁**只在同一个 `BshEngine` 内**成立，且块内调用 `ui()` / `Thread.sleep` 等让出闸门的操作时互斥临时失效；② 脚本对象 `to_java` 给 Java 后是新建的 `ScriptHandle` / 接口代理，Java 侧 `synchronized (handle)` 与脚本侧 `synchronized (obj)` **锁的不是同一个对象**，两边完全不互斥。持锁期间回调引擎仍可能与其他 Java 线程互等（与 Java 一致） | 跨线程互斥统一用 Java 注入的锁对象（`ReentrantLock` 或 `Object`）；需要 Java 与脚本共用一把锁时，把锁对象从 Java 注入脚本，两边都 `synchronized` 同一个 Java 对象 |

### 3.2 功能缺口

| 缺口 | 说明 |
|---|---|
| 无 `module-info` 语义 | 写不报错，但完全被忽略 |
| 无字符串模板 / `_` / 隐式类 | Java 21 预览、Java 22 特性都不支持 |
| 注解不保留 | 不能在脚本里做「运行期读注解」的框架 |
| 匿名内部类不能继承 final 类 | `new String("a") { }` 报 `EvalError: an anonymous class cannot extend the final Java class String`，与 Java 的编译错误一致 |
| 无编译期常量 | 没有常量折叠，`final` 只是修饰；`case` 标签可以写变量（运行期比较） |
| 无调试器 | 解析错误 `Parse error at line N col M`，运行期异常文本带行号 |
| 无沙箱 | 脚本权限 = 宿主应用权限，可读文件、反射任意类 |
| Android 隐藏 API | 受系统 non-SDK 限制，`@UnsupportedAppUsage` 之类会被拦 |
| Compose 应用没有 `R.id` / `R.layout` | 本仓库 APK 里只有 `R$color/drawable/mipmap/string/style`；别的项目若有 XML 布局则 `R.id` 存在（前提是不被 R8 裁掉） |
| 脚本间无隔离 | 同一会话所有脚本共享顶层命名空间 |

### 3.3 数值与类型细节（容易踩）

| 场景 | 实际行为 |
|---|---|
| `1 / 2` | `0`（整数除法） |
| `1.0 / 2` | `0.5` |
| `long` 与 `int` 混算 | 提升到 long；`Integer`/`Long` 包装对象用 `==` 比较是引用比较（与 Java 一致） |
| `float` 字面量 | `1.5` 是 f64；要 f32 写 `1.5f` |
| 浮点数转字符串 | `print`、字符串拼接与 `Double.toString` / `Float.toString` 一致：绝对值在 `[1e-3, 1e7)` 内用小数并至少保留一位（`100.0`、`0.001`、`1234567.89`），其余用科学计数法（`1.0E20`、`1.0E-4`、`4.9E-324`）；`0.0`、`-0.0`、`NaN`、`Infinity` 同 Java |
| 数字下划线 | 见 1.1：`_` 只能夹在两个数字之间，位置不对直接报解析错误 |
| `byte` / `short` | 没有独立 Value，按 int 处理；传给 Java 方法按目标参数类型装箱 |
| `char` | 独立类型，按 Java 的 16 位无符号语义保存：`'\uD800'` 这类孤立代理项合法，`(char) 0xD800` 得 55296（越界按低 16 位截断），`++` 自 0xFFFF 回绕到 0；`"a".charAt(0) == 'a'` 为 true，`char + int` 得 int。孤立代理项 `print` 时输出 `\uD800` 转义文本 |
| 数组协变 | 组件类型不同的对象数组 `System.arraycopy` 交回 JVM 抛 `ArrayStoreException`；编译期可赋值性按 Java 规则：基本类型组件的数组（`int[]`）不能赋给/强转 `Object[]`，但 `int[][]` 可以（组件 `int[]` 本身是引用类型），多维数组也能直接赋给 `Object` |
| 字符串索引 | `substring`/`charAt` 越界（负索引、`end > length`、`end < start`）抛 `StringIndexOutOfBoundsException`，不静默夹到合法区间；`indexOf(s, from)` 与 Java 一致：负 `from` 按 0 处理，超过长度时只有空串命中（返回 `length()`），其余返回 -1 |
| 重载解析 | 脚本类的构造器/方法重载在类型检查期按实参类型打分挑选（完全匹配 > 可赋值 > 类型未知），与运行期 `pick_overload` 同序；所有候选都不兼容时退回第一个 arity 匹配，保持原有报错路径 |
| 字段默认值 | 未写初始化表达式的实例字段与静态字段都按 JLS 隐式初始化：数值 `0`、`boolean false`、`char '\u0000'`、引用/数组 `null`；实例字段在继承链上每层于构造器执行前占位（父构造器回调子类方法时也能读到正确默认值），静态字段在类初始化第 1 步占位后再跑初始化表达式/枚举常量/`static {}` |
| 循环静态初始化 | 进入类初始化时立即置「正在初始化」标记（不等 body 跑完），`class A { static A instance = new A(); }`、`static int y = B.y + 1`、`C`/`D` 互相引用都不会递归重入，读到的是字段类型默认值（与 Java 12.4.2 的「同线程重入直接返回」一致）；初始化抛错则回滚标记，下次使用重试 |
| 按需加载脚本类 | `ensure_class` 按包路径加载同名 `.java`，候选顺序为「当前文件目录 → 显式 `import` → 通配符包（`import a.b.*;` 后写 `Foo` 会去 `a/b/Foo.java`）→ 同包/全名」，只有加载成功才写入 `loaded`；读取/解析/类型检查失败不缓存，同一会话内修好文件后再次引用会重新加载。加载失败直接上抛原始错误并带上文件路径（如 `.../pk16/Bad.java: Parse error at line 2: ...`），不再退化成「Class not found」 |
| 空值 | `null` 参与算术 → 运行期错误文本，不是编译错误 |

---

## 4. 实现思路

### 4.1 分层

```
┌──────────────────────────────────────────────┐
│ 宿主 App（Java/Kotlin）                      │
│   BshEngine（门面，复用 16MB 栈 worker + Closeable）│
│   NativeBsh（JNI 声明 + 可重入闸门）          │
└───────────────┬──────────────────────────────┘
                │ JNI
┌───────────────▼──────────────────────────────┐
│ librbsh.so（Rust）                            │
│  lib.rs    JNI 入口、会话表、异常兜底          │
│  lexer.rs  → parser.rs → typecheck.rs         │
│  interp.rs 求值、作用域、类表、package 加载    │
│  java.rs   反射桥、装箱/拆箱、方法选择、缓存   │
└───────────────┬──────────────────────────────┘
                │ 固定的静态方法调用
┌───────────────▼──────────────────────────────┐
│ JavaBridge（Java/Kotlin，反射与代理的唯一出口）│
│  BshHost（onOutput / onError / onResult）      │
└──────────────────────────────────────────────┘
```

### 4.2 值模型

`Value` 枚举（Rust）：

| 变体 | 含义 |
|---|---|
| `Null` | `null` |
| `Bool` | boolean |
| `Int(i32)` | int / byte / short |
| `Long(i64)` | long |
| `Float(f64)` | double |
| `Float32(f32)` | float |
| `Str(String)` | String |
| `Char(char)` | char |
| `Obj(GlobalRef)` | Java 对象（跨 eval 长期持有） |
| `Array(Rc<ArrayVal>)` | Java 数组的本地副本 |
| `ScriptObj` | 脚本类实例 |
| `ClassRef` | 类引用/静态成员入口（`@method:` `@field:` `@ctor:` `@anno:` 前缀区分）；`@` 开头的占位符传给 Java 时直接转成 `null`，不会走 `Class.forName`。`instanceof` 上只有 `@method:`/`@field:`/`@ctor:` 匹配 `java.lang.reflect.Member`，`@anno:` 只匹配 `java.lang.annotation.Annotation` |
| `Lambda` | 脚本 lambda |
| `MethodRef` | `Foo::bar` 方法引用 |

### 4.3 会话状态（`Session`）

- 变量作用域栈（`scopes`）、函数表、脚本类表（`classes`）；
- 当前 `package`、`source_path`、`script_root`；
- `imports` / `wildcards` / `static_imports`；
- 类名解析缓存 `resolved_names`（import 时整体清空）；
- 输出缓冲 `pending_out` + 上次冲刷时间；
- `last_value`（最后一条顶层表达式，供 `onResult`）；
- 调用深度 `depth`（上限 500）。

`run_file` 每次执行：重置 package、清空方法引用/脚本对象/lambda 三种注册表、清空本轮 `loaded`，但**不清普通变量、不清 `imports`、不清脚本类定义**。lambda 的 id 单调递增，所以上一次 eval 留下的代理只会报 `lambda is no longer valid`，不会误命中新闭包。脚本对象 id 取自实例指针低 48 位、跨 eval 会复用，因此 Kotlin 侧 `JavaBridge.scriptProxies`（脚本对象 → 接口代理缓存）也在 `NativeBsh.eval` 进入时清空，否则同一会话内每轮 eval 的代理只增不减。

### 4.4 桥调用协议（java.rs）

每次 Java 交互的固定流程：

1. 从 `Cache` 取 `JavaBridge` 类引用（进程级 `GlobalRef`）；
2. 按方法名取 `JStaticMethodID`（带缓存，签名是常量）；
3. 把 `Value` 装箱成 `jobject`（复用 `Integer/Long/Double/Float/Boolean/Character` 包装器缓存）；
4. 在 `with_local_frame` 里执行调用，**每次调用自带局部引用帧**，避免长循环耗尽引用表；Java 数组转脚本数组时按**每 256 个元素一批**开帧，几十万元素的 `String[]` 也不会把局部引用表一次性撑大；
5. 返回值按 `typeTag` 还原成 `Value`；
6. 若挂起 Java 异常：`exception_clear` + 保存 `Throwable` 全局引用（供脚本 `catch` 绑定）+ 转成文本。

### 4.5 输出攒批

- 常量：`OUT_FLUSH_BYTES = 8192`、`OUT_FLUSH_INTERVAL = 100ms`；
- 冲刷时机：缓冲超限、距上次 ≥100ms、每条顶层语句结束、脚本结束、报错前；
- `onError` 前一定先冲刷 stdout，保证两路输出在宿主侧的先后顺序；

### 4.6 闸门（线程安全）

- `NativeBsh.gate` 是 `ReentrantLock`，所有 JNI 入口先 `lock()`；
- 同一线程可重入（脚本 → Java → 脚本回调）；
- 两处主动 `releaseGate()`：`JavaBridge.ui(...)` 等主线程、`Thread.sleep` 等阻塞调用 → 防止互等死锁；
- 让出闸门是「两步」的：`releaseGate()` 先调 `nativeSuspend()` 把本线程的调用帧（作用域栈、`this` 栈、类栈、递归深度）从会话里摘走，再解锁；`reacquireGate()` 拿到锁后调 `nativeResume()` 接回。Rust 侧 `SUSPENDED` 是 thread-local 栈，支持同一线程多层嵌套挂起；每份帧记录所属会话句柄，`nativeResume` 只接回当前会话的帧，`nativeDestroy` 会丢弃本线程上属于该会话的残留帧（帧里持有脚本对象/数组的 `Rc`，不丢会活到线程退出）；
- `nativeSuspend()` 返回 `jboolean`：摘帧 panic 时返回 `false` 并在 logcat 打一条 `Log.e("rbsh", ...)`；`releaseGate()` 据此**不解锁**并返回 0（等待的一方会走到超时），`reacquireGate(0)` 原地返回，因此只有摘帧成功才会 `nativeResume`。半挂起状态（帧摘了一半、闸门又放开）会让两个线程的帧在同一份作用域栈里交错，正是缺陷 #1 的原症状；
- 摘下帧后会话里只留顶层（全局）作用域，因此挂起期间别的线程进入不会和本线程的局部变量交错；但顶层全局变量是共享的，恢复后读到的是别的线程写入的最新值；
- 主线程的脚本回调走 `tryEnterGate()`（抢不到就跳过/延后），避免主线程挂起导致 ANR。

### 4.7 脚本类模型

- 类定义注册为 `ClassInfo`（字段、方法、构造器、父类、接口、静态成员、类型参数）；
- 实例是 `ScriptObj`，字段存在自己的 map 里；
- 方法调用按「实例 → 类 → 父类」查找，支持重写与 `super`；
- 与 Java 交互时用 `ScriptHandle` 代理，保证 `equals/hashCode/toString` 回到脚本。

---

## 5. 建桥怎么建（按 Java 说）

### 5.1 三条硬约束

1. **包名/类名固定**：Rust 里 `const BRIDGE = "me/lengyu/rbsh/engine/JavaBridge"`，且 `getClassLoader` 返回 `me.lengyu.rbsh.engine.BshEngine` 的 ClassLoader。不想改 Rust，就必须保持包名 `me.lengyu.rbsh.engine`。
2. **JNI 符号名固定**：`Java_me_lengyu_rbsh_engine_NativeBsh_<方法名>`。类名/包名/方法名任一改动都要重编 `.so`。
3. **方法必须是 `public static`**，且签名与 Rust 的 `SIG_*` 常量完全一致（见 5.4）。Kotlin 的 `@JvmStatic` 可以，Java 直接写 `public static` 即可。

### 5.2 集成步骤（Java 项目）

1. 拷贝 `BshHost`、`BshEngine`、`JavaBridge`、`NativeBsh`（或按表用 Java 重写）到 `me.lengyu.rbsh.engine`；
2. 把 `librbsh.so` 放进 `src/main/jniLibs/arm64-v8a/` 与 `jniLibs/x86_64/`；
3. `System.loadLibrary("rbsh")`（`NativeBsh` 静态初始化里已做，失败不崩溃，`isLoaded=false`）；
4. `BshEngine.create(host)`，为 `null` 说明 `.so` 没加载成功（用 `BshEngine.loadError()` 看原因）；
5. 所有 `eval` 都投递到 `BshEngine` 内部那条复用的大栈工作线程并同步等待结果（同一线程重入时直接内联执行）；
6. 不用时 `engine.close()` 释放会话（GlobalRef、类表、缓冲）。

> Java 宿主调用 Kotlin 门面时注意写法：`BshEngine.Companion.create(host)`、`BshEngine.Companion.loadError()`、`JavaBridge.INSTANCE.attach(activity)`（这是 Kotlin `companion object` / `object` 的字节码形态；在 Kotlin 里写就省略 `.Companion` / `.INSTANCE`）。

### 5.3 `BshHost`（宿主回调，3 个方法）

```java
public interface BshHost {
    void onOutput(String text); // print / System.out
    void onError(String text);  // 语法错误、运行期异常、System.err
    void onResult(String text); // 最后一条顶层表达式的值
}
```

- 回调可能在**任意线程**（通常是 eval 线程），实现方自己切主线程；
- `onError` 里不要抛异常，Rust 侧会吞掉并继续；
- `onResult` 只在最后一条顶层语句是表达式且值不为 null 时触发。

### 5.4 `JavaBridge`：Rust 会调用的全部静态方法

> 这些方法是**唯一反射出口**，签名不能改。Rust 按静态方法调用，所以 Java/Kotlin 侧必须能解析成静态符号：Kotlin 版几乎都标了 `@JvmStatic`（`attach` 例外，Java 调 `JavaBridge.INSTANCE.attach(...)`）；Java 版直接写 `public static`。

| 方法 | 签名 | 用途 |
|---|---|---|
| `newInstance` | `Object newInstance(String className, Object[] args)` | `new Foo(...)`，含重载/varargs |
| `invoke` | `Object invoke(Object target, String name, Object[] args)` | 实例方法调用 |
| `callStatic` | `Object callStatic(String className, String name, Object[] args)` | 静态方法调用 |
| `getStaticField` | `Object getStaticField(String className, String field)` | 读静态字段 |
| `setStaticField` | `Object setStaticField(String className, String field, Object value)` | 写静态字段 |
| `getField` | `Object getField(Object target, String field)` | 读实例字段 |
| `setField` | `Object setField(Object target, String field, Object value)` | 写实例字段 |
| `toStringValue` | `String toStringValue(Object value)` | 字符串化（null → `"null"`） |
| `isClass` | `boolean isClass(String name)` | 类是否存在（带负缓存） |
| `boxArray` | `Object[] boxArray(Object value)` | 数组/Iterable → `Object[]` |
| `iterate` | `Object[] iterate(Object value)` | 迭代器展开（失败返回 null） |
| `isInstance` | `boolean isInstance(Object value, String className)` | `instanceof` / catch 匹配 |
| `isAssignable` | `boolean isAssignable(String from, String to)` | 按擦除类型判断可赋值 |
| `isInterface` | `boolean isInterface(String className)` | 是否接口 |
| `hasStaticMethod` | `boolean hasStaticMethod(String className, String name, Object[] args)` | 静态重载是否存在 |
| `hasMethod` | `boolean hasMethod(String className, String name)` | 方法名是否存在 |
| `classObject` | `Object classObject(String className)` | 取 `Class` 对象 |
| `classMeta` | `String[] classMeta(String className)` | `[修饰符, 父类全名, 接口全名...]` |
| `methodMeta` | `String[] methodMeta(String className, String methodName)` | `[修饰符, 返回类型, 形参类型...]` |
| `typeParams` | `String[] typeParams(String className)` | 类型参数，编码 `t:名字\|上界1&上界2` |
| `genericMethod` | `String[] genericMethod(String className, String methodName, String[] argTypes)` | 方法泛型签名，空串=类型未知 |
| `genericConstructor` | `String[] genericConstructor(String className, String[] argTypes)` | 构造器泛型签名 |
| `genericField` | `String genericField(String className, String field)` | 字段泛型类型 |
| `supertypeOf` | `String supertypeOf(String className, String target)` | 作为 target 超类型时的泛型形式 |
| `makeProxy` | `Object makeProxy(long session, long id, String interfaceName)` | 脚本 lambda → 接口代理 |
| `scriptProxy` | `Object scriptProxy(long session, long id, String interfaceName)` | 脚本对象 → 接口代理 |
| `clearScriptProxies` | `void clearScriptProxies()` | 清空 `scriptProxies` 缓存（`NativeBsh.eval` 每次执行前调用） |
| `lambdaHandle` | `Object lambdaHandle(long session, long id)` | 构造 `LambdaHandle` 标记对象 |
| `scriptHandle` | `Object scriptHandle(long session, long id)` | 构造 `ScriptHandle` 标记对象 |
| `typeTag` | `int typeTag(Object value)` | 返回值类型标签（下表） |
| `activity` | `Object activity()` | 脚本用：拿宿主 Activity |
| `attach` | `void attach(Activity activity)` | 宿主安装 Activity（弱引用） |
| `ui` | `void ui(Runnable action)` | 脚本用：切主线程执行并等结果 |
| `samInterfaceFor` | `String samInterfaceFor(String methodName, int arity)` | 在常见函数式接口列表里找 SAM 方法名和参数个数都匹配的接口，找不到返回 null（从容器取出的无类型 lambda 调用方法时使用） |
| `superInvokeRet` | `RetHolder superInvokeRet(Object self, String superName, String name, Object[] args)` | 脚本子类里的 `super.m()`：对 Java 父类做非虚调用（`MethodHandles.unreflectSpecial`），不经过子类的重写 |

> 上表只列出主要方法。`JavaBridge` 里另有若干内部辅助方法（句柄分配 `handle*`、带返回标签的 `*Ret` 系列、匿名子类相关的 `makeSubclass` / `subclassInvoke` / `scheduleSubclass`、回调保护 `topLevelCallback` 等），它们同样经 Rust 按名字静态调用，改名或改签名前先在 `java.rs` 里搜索方法名。

`typeTag` 常量（Rust `Kind` 必须与此一致）：

| 值 | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 类型 | null | 数组 | String | int | long | double | float | boolean | char | 脚本对象 | 其他 | byte | short |

### 5.5 `NativeBsh`：JNI 符号（11 个 native 方法）

| Kotlin/Java 声明 | 说明 |
|---|---|
| `nativeCreate(BshHost host, long key): long` | 建会话，返回 handle |
| `nativeEval(long h, String script, String path, String root): int` | 执行脚本，0=成功 |
| `nativeDestroy(long h)` | 销毁会话 |
| `nativeLambdaCall(long h, long id, String method, Object[] args): Object` | lambda 代理回调 |
| `nativeScriptCall(long h, long id, String method, Object[] args): Object` | 脚本对象代理回调 |
| `nativeSubclassCall(long h, long token, String method, Object self, Object[] args): Object` | 匿名子类的方法回调 |
| `nativeSetGlobal(long h, String name, Object value): int` | 注入全局变量 |
| `nativeDefineFunction(long h, String name, Object receiver, String method): int` | 注入函数 |
| `nativeHasFunction(long h, String name): boolean` | 是否有顶层函数 |
| `nativeCallFunction(long h, String name, Object[] args): Object` | 调顶层函数 |
| `nativeSuspend(): boolean` | 放开闸门前摘下本线程的调用帧；返回 false 表示摘帧失败，不能放行 |
| `nativeResume()` | 重新持有闸门后把调用帧接回 |

Kotlin 这一层还负责闸门：`releaseGate(): Int` / `reacquireGate(Int)` / `tryEnterGate(): Boolean` / `exitGate()`。

### 5.6 两个标记类

```java
final class LambdaHandle { final long session, id; }
final class ScriptHandle { final long session, id; /* equals/hashCode/toString 会回调脚本 */ }
```

- 它们只是把「会话 + 脚本闭包 id」传回 Rust 的载体，不要做业务；
- `ScriptHandle.equals/hashCode/toString` **必须**回调脚本（本仓库已实现），否则脚本对象放进 `HashSet` / `Map` 会退化成引用比较；
- 代理创建走 `Proxy.newProxyInstance`，所以脚本对象/lambda **只能实现接口**，不能代理抽象类。

#### 抽象类 / 具体类：宿主动态生成真实子类

`new SomeJavaClass(实参) { ... }` 不走 `Proxy`：宿主在运行期生成一个真实的子类
（类名形如 `rbsh.gen.S…`，见 `JavaBridge.makeSubclass`），类体里重写的方法按 token 回到脚本
闭包（`subclassInvoke` → `nativeSubclassCall`）。所以实例可以直接交给 Java API，
父类不能是 final（`new String("a") { }` 报 `an anonymous class cannot extend the final Java class String`）。
已实测的范围见 7.3 #26；以下情况仍建议在宿主侧写 adapter。

宿主侧 adapter 的做法是写一个真实子类，把方法转发成脚本顶层函数：

```kotlin
// 宿主侧（Kotlin）：真实继承抽象类，方法转发到脚本
class ScriptOutlineProvider(private val engine: BshEngine) : ViewOutlineProvider() {
    override fun getOutline(view: View, outline: Outline) {
        engine.callFunction("outline", view, outline)
    }
}
```

```java
// 脚本侧：provider 由宿主 setGlobal 注入
void outline(View view, Outline outline) {
    outline.setRoundRect(0, 0, view.getWidth(), view.getHeight(), 24);
}
view.setOutlineProvider(provider);
```

`callFunction` 在脚本工作线程上重入是安全的（同线程直接执行），所以这种「Java → 脚本」
回调不会死锁。与动态子类相比，adapter 的代码在编译期确定，适合需要继承多个层级、
要在构造器里调用方法、或父类是宿主自己的类而动态生成没有验证过的场景。

### 5.7 ProGuard / R8

- 本仓库 release 关闭了压缩混淆；给别的项目用时最稳的做法同样是 `isMinifyEnabled = false`；
- 如果必须开 R8，至少 keep：

```proguard
-keep class me.lengyu.rbsh.engine.** { *; }
-keep interface me.lengyu.rbsh.engine.BshHost { *; }
-keep class * implements me.lengyu.rbsh.engine.BshHost { *; }
-dontwarn me.lengyu.rbsh.engine.**
```

以及脚本要反射访问的业务类（`-keepclassmembers class com.yourapp.** { *; }`）。
否则方法名/字段名被改写后，`methodMeta` / 反射调用会找不到。

### 5.8 Activity / UI 线程

```java
JavaBridge.INSTANCE.attach(activity);   // Java 宿主（Kotlin 里直接 JavaBridge.attach(activity)）
// 脚本里（JavaBridge 不在 31 个兜底包里，必须 import 或写全名）：
// import me.lengyu.rbsh.engine.JavaBridge;
// Activity act = (Activity) JavaBridge.activity();
// JavaBridge.ui(() -> act.runOnUiThread(...));  // 脚本 lambda 作为 Runnable
```

- `activity()` 是**弱引用**，Activity 销毁后返回 null，脚本要做判空；
- 脚本跑在 worker 线程，直接改 UI 会抛 `CalledFromWrongThreadException`；
- `JavaBridge.ui(...)` 会把动作投到主线程并最多等 10 秒，期间释放闸门，避免与主线程脚本回调互等。

### 5.9 用 Java 重写桥的注意点

1. 所有方法 `public static`，参数/返回值统一用 `Object`，数组用 `Object[]`；`Object...` 也可以（编译后同为 `[Ljava/lang/Object;`），但**不要加默认参数**，否则会生成 `$default` 方法而 Rust 只认原方法名。
2. 不要返回 Kotlin 特有类型（`Unit`、`Pair` 等），Rust 会按 `typeTag` 判定失败。
3. 方法查找/类查找必须自带缓存（`ConcurrentHashMap`），否则每次调用都全量反射，性能会退回优化前。
4. `newInstance`/`invoke`/`callStatic` 捕获 `InvocationTargetException` 后要抛出 `targetException`，否则脚本 `catch` 拿到的是包装异常。
5. 任何抛出都要是 `RuntimeException` 子类；Rust 通过 `exception_occurred` 取 `Throwable` 交给脚本。
6. `resolveClass` 必须支持：基本类型名、`Foo[]`、嵌套类 `.`→`$`、31 个兜底包。

---

## 6. package 特性：把脚本拆成多个 `.java` 文件

### 6.1 它解决什么

不写 `package` 时，脚本里 `class Foo {}` 只以 `Foo` 这个扁平名注册在会话类表里，别的文件无法参与解析，拆文件只能靠宿主拼字符串。

支持 `package a.b;` 之后，解释器具备和 javac 类似的按目录找源文件能力：

- 本文件顶层类注册为 `a.b.Foo`（嵌套类为 `a.b.Outer$Inner`）；
- 宿主把当前文件路径 `path` 与脚本根目录 `root` 传给 `eval`；
- 遇到未知类型名时，按 `<root>/a/b/Foo.java` 去磁盘找，找到就**只登记定义**（`package` / `import` / `func` / `class`），**不执行被加载文件的顶层语句**；
- 同包类型可直接用简单名，跨包用 `import`。

### 6.2 生效条件（缺一不可）

| 条件 | 细节 | 不满足时 |
|---|---|---|
| 文件头声明 `package a.b;` | 必须是**第一条语句**、只能有一条 | `Parse error: package declaration must be the first statement` / `duplicate package declaration` |
| `eval(script, path, root)` 传入 `root` | 同一会话传过一次即可，`script_root` 只被非 null 覆盖 | `ensure_class` 直接返回 null，不找文件 |
| 被引用文件放在 `<root>/a/b/X.java` | 扩展名必须是 `.java`，大小写敏感 | 视为不存在 |
| 建议同时传 `path` | 用于「先查当前文件同目录」；并加入本轮 `loaded` 防重复 | 仍可按包路径找到，只是少了同目录兜底 |

`package` 缺失时即使传了 `root` 也不会启用按目录加载——这是刻意的，避免影响旧脚本。

### 6.3 目录布局

```
/data/user/0/<your.pkg>/files/scripts/      <- root
├── app/
│   ├── Main.java                            package app;
│   ├── model/
│   │   └── User.java                        package app.model;
│   └── util/
│       └── Fmt.java                         package app.util;
```

规则只有一条：`a.b.C` → `<root>/a/b/C.java`。`root` 必须是**包目录的父目录**，不能写成 `.../scripts/app`。

### 6.4 加载顺序（`ensure_class` 的真实候选列表）

| 顺序 | 候选 | 说明 |
|---|---|---|
| 1 | 已注册类表 | 精确名命中，或 `.`→`$` 命中 |
| 2 | `imports` 精确映射 | `import a.b.Foo;` 后写 `Foo`，`do_import` 已把它补成完整名 |
| 3 | 当前文件同目录 `<dir>/<Simple>.java` | 只在传了 `path` 时有 |
| 4 | 名字含点：`<root>/<name 路径>.java` | 如 `app.util.Fmt` |
| 5 | 名字含点：`<root>/<当前包>.<name>.java` | 相对当前包 |
| 6 | 简单名：`<root>/<当前包>/<name>.java` | 同包引用 |

逐个 `is_file()`，第一个存在就 `declare_file` 并重新确认注册名；全都不存在返回 null，再回落到 Java 类解析。**候选列表里没有通配符 import**，见 6.6 第 3 条。

### 6.5 `import` 的两种语义

- `import app.util.Fmt;`
  先按绝对名找 `<root>/app/util/Fmt.java`；不存在再试相对名 `<root>/<当前包>/app/util/Fmt.java`，存在则补成 `<当前包>.app.util.Fmt`；都不存在就保持原样交给 Java 类解析。
- `import app.util.*;`
  登记绝对包 `app.util`，同时登记相对包 `<当前包>.app.util`（若已以当前包开头则不重复）。
  通配符只参与 **Java 类**解析（`resolve_class_name` 里用 `java::is_class` 探测），**不会触发脚本类文件加载**。

`import` 是**会话级累积**的：`run_file` 不会清空 `imports` / `wildcards` / `static_imports`，下一次 eval 仍看得到上一次的 import，同名简单名会被后来的 import 覆盖。

### 6.6 三条实用规则与限制

1. **入口文件可以写顶层语句，依赖文件不要写。**
   `declare_file` 只收集定义，依赖文件里的 `System.out.println(...)`、赋值、调用都不会执行。把「启动代码」留在入口文件末尾即可，例如入口最后一行 `new Main().run();`，它的值会走 `onResult`。

2. **脚本类优先于同名 Java 类。**
   `lookup_var` / `new` 都是先 `ensure_class`，命中脚本类就直接用；只有脚本类找不到才走 `java::is_class`。别让脚本文件名和要用的 Java 类重名（例如 `<root>/java/util/List.java` 会把 `List` 抢走）。

3. **通配符不会按需加载脚本类。**
   `import app.util.*;` + `Fmt` 不会去找 `<root>/app/util/Fmt.java`。三种可行写法：
   - `import app.util.Fmt;`（推荐）；
   - 直接写全名 `app.util.Fmt`；
   - 先通过别的方式把 `Fmt` 加载进会话（之后简单名会靠类表后缀匹配命中）。

4. **嵌套类先有外层。**
   `Outer.Inner` 依赖 `Outer` 已经被加载（同一个 `Outer.java` 内会自动登记全部嵌套类型）。跨文件只写 `Outer.Inner` 时不会去加载 `Outer.java`，先 `new Outer()` 或先 `import` 外层即可。

5. **跨文件继承/实现接口可用。**
   `class B extends A` 时 `rewrite_supertypes` 会对 `A` 调 `ensure_class`，按同样规则去磁盘加载；接口同理。父类型找不到时保留原名，真正 `new B()` 才报错。

6. **热改文件注意静态状态残留。**
   每次 eval 都会重新读文件并覆盖类定义（`info.def = def`），但 `statics` 不清空、`inited` 不重置。改脚本后同名类的静态字段还是上一轮的值。

7. **避免循环依赖。**
   `loaded` / `loading` 会阻止 A→B→A 无限递归，但 B 加载时 A 可能尚未注册，B 里引用 A 的类型会解析失败。把公共类型抽到第三方文件。

8. **文件必须是 UTF-8。**
   依赖文件用 `std::fs::read_to_string` 读取，非 UTF-8 会报 `cannot load ...`。

### 6.7 完整示例

`<root>/app/model/User.java`

```java
package app.model;

class User {
    private String name;
    private int level;

    User(String name, int level) {
        this.name = name;
        this.level = level;
    }

    String bump() {
        return name + ":" + (++level);
    }
}
```

`<root>/app/util/Fmt.java`

```java
package app.util;

import app.model.User;

class Fmt {
    static String describe(User u) {
        return "user=" + u.bump();
    }
}
```

`<root>/app/Main.java`（入口）

```java
package app;

import app.model.User;
import app.util.Fmt;

class Main {
    String run() {
        User u = new User("ai", 3);
        return Fmt.describe(u);
    }
}

new Main().run();
```

宿主调用：

```java
String root = new java.io.File(getFilesDir(), "scripts").getAbsolutePath();
String path = root + "/app/Main.java";
String src  = readUtf8(path);                 // 入口源码由宿主读进来
int rc = engine.eval(src, path, root);        // 关键：path + root 都要给
```

实际结果：

- 执行顺序：Main 的定义登记完 → 顶层 `new Main().run()` → `User` 未注册，按 import 映射找到 `app/model/User.java` → `Fmt` 同理 → 返回 `user=ai:4`；
- 该字符串是最后一条顶层表达式语句的值，走 `onResult("user=ai:4")`；
- `User.java` / `Fmt.java` 里即使写了顶层语句也不会执行；
- 之后在同一会话里再 `eval` 别的脚本，`app.model.User` 等类型仍在类表里，可直接用，不必再给 `root`（但给了更稳）。

---

## 7. 适配清单：必须注意的地方

### 7.1 线程与生命周期

| # | 事实 | 后果 / 做法 |
|---|---|---|
| 1 | `BshEngine.eval` 把调用投递到内部一条**复用**的 16MB 栈 `rbsh-eval` 线程（单线程 `ExecutorService`，daemon）并同步等待 | 调用线程会一直阻塞到脚本结束。**绝不要在主线程 eval**，放后台线程/协程 IO |
| 2 | 同一条工作线程被所有 eval 复用；从该线程内部再次 eval（脚本 → Java → 宿主桥 → eval）会直接内联执行，避免单线程池自等死锁 | 可以依赖线程身份/ThreadLocal，`onOutput` 的线程在会话存活期间固定；`close()` 会 `shutdown()` 该线程 |
| 3 | 会话闸门是 `ReentrantLock` | 同一会话的 eval/lambdaCall 串行执行，不会并行；要并行就建多个 `BshEngine`（状态互不相通） |
| 4 | 脚本 → Java → 再回调脚本 是可重入的 | `lambdaCallEntered` 放行同一线程的重入；但回调里不要长时间阻塞 |
| 5 | 只有 `JavaBridge.ui()` 等少数路径会 `releaseGate` | 自定义桥若在 Java 里等另一线程回头调脚本，必须自己 `releaseGate/reacquireGate`，否则互等 10 秒超时 |
| 6 | lambda、方法引用、脚本对象三种注册表都在**每次 eval 开头清空**，Kotlin 侧 `JavaBridge.scriptProxies` 代理缓存同时清空 | 同一次 eval 内注册的代理，在本次执行期间（含 Java 异步回调）可正常使用，且同一脚本对象多次传给 Java 会复用同一个代理对象；上一次 eval 留下的代理再回调会报 `lambda is no longer valid` / `method reference is no longer valid` / `script object is no longer valid`。需要跨 eval 的长期回调，就在新一次 eval 里重新注册 |
| 7 | `close()` 幂等，关闭后 handle 置 0 | Activity 销毁时先取消自己的任务再 `close()`；关闭后再 eval 返回错误码 |
| 7a | 脚本自己起的线程（`new Thread(r).start()`、线程池任务、定时器）里执行脚本回调时，如果当前线程**不在**脚本调用链上（即这次回调不是由某次 eval / `lambdaCall` 同步触发的），回调出错不会把异常抛给 Java 线程 | 错误文本照常走 `onError`，并记一条 logcat `script callback failed`（tag `rbsh`）；该次回调到此为止，按返回类型返回 `0` / `false` / `null`，**进程不会退出**。修复前这类错误是未捕获异常，会直接杀掉进程。仍处在脚本调用链上的回调（如 `list.sort(cmp)` 触发的比较）照常抛出，交给脚本自己的 `try/catch` |
| 8 | 会话不持久化 | 进程重启后全局变量、函数、脚本类全部丢失，源码需要宿主自己存盘 |

### 7.2 输出、结果与错误

| # | 事实 | 做法 |
|---|---|---|
| 9 | 输出攒批：8KB 或 100ms 阈值，另在每条顶层语句结束 / 脚本结束 / 报错前强制冲刷 | 不要把 `onOutput` 当同步信号；日志时间戳会成簇出现 |
| 10 | `print` / `println` 都自动换行；`System.out.print` 不换行 | 混用时排版按这个规则算 |
| 11 | `onResult` 取的是「最后一条顶层表达式语句」的值，非 null 才回调；声明、`void` 调用不会更新它 | 赋值也是表达式，`x = 1;` 作为最后一句会得到 `1`；前面的表达式值会一直保留到脚本结束 |
| 12 | 失败返回非 0，同时 `onError` 已收到文本 | 返回码和错误回调都要处理；错误文本首行是 `Parse error:` / `EvalError: ` / `java.xxx` |
| 13 | `catch (Exception e)` 绑定的是真实 `Throwable`（`LAST_THROWABLE`） | 不要只把异常当字符串打印，可以 `e.getMessage()`、`e.getClass().getName()` |
| 14 | 三个回调可能都在 worker 线程 | 更新 UI 必须 `post` 到主线程 |
| 14a | 回调失败（lambda / 脚本对象 / `callFunction`）走两条通道 | 先 `onError` 拿到文本，再向 Java 调用方抛 `ScriptError`（栈顶是脚本函数）；不要只 catch 异常而忽略日志。例外：不在脚本调用链上的线程（脚本自己起的线程、线程池等）只走 `onError` 和日志，向 Java 返回默认值，见 7.1 #7a |
| 14b | `BshEngine.create` 返回 null 时 | session 初始化失败或 native 侧 panic，原因会走 `onError`，同时 logcat 里有一条 tag 为 `rbsh` 的 `Log.e`；排查看这两处 |

### 7.3 表达式语义差异（和 Java 不完全一样）

| # | 写法 | 实际行为 |
|---|---|---|
| 15 | `==` | 两个字符串**按内容**比较（脚本里所有 String 都是 `Value::Str`，含 Java 方法返回的）；其他对象按引用；数组/脚本对象/lambda 按指针。`new String("a") == "a"` 为 false |
| 16 | 整数运算 | 32 位环绕（`Int`），除法截断：`1/2 == 0`；任一操作数为 long 才走 64 位；除零抛 `java.lang.ArithmeticException: / by zero` |
| 17 | 浮点字面量 | 默认 double；要 float 写 `1.5f`（`Value::Float32`），传 float 形参也会被自动转换 |
| 18 | 数值形参 | 会自动收窄/拓宽（`byte`/`short`/`int`/`long`/`float`/`double`），溢出不报错，别依赖具体截断结果 |
| 19 | char 与 String | `'a'` 是 Char、`"a"` 是 Str；Char 传 String 形参会转成字符串，**String 传 char 形参不会**，会报没有匹配方法 |
| 19a | 孤立代理项 | `char` 按 16 位保存，`'\uD800'`、`new char[]{'\uD800'}`、Java 返回的 char[] 都原样保留。但 **Rust 的 String 是 UTF-8，存不了孤立代理项**：Java 方法返回含孤立代理项的 String 时，脚本侧会直接报 `java.lang.IllegalArgumentException: string contains unpaired UTF-16 surrogate`，而不是把它变成 `"���"`。正常文本（含 emoji 等非 BMP 字符）不受影响 |
| 20 | 泛型 | 运行期擦除，`List<String>` 取出来是 Object，要强转；静态类型检查由 `typecheck` 做。例外是 lambda：从容器取出后可以直接调用接口方法，引擎按方法名匹配（见 1.5 的 lambda → Java） |
| 20a | 语句末尾的分号 | 输入正好结束时可以省略：`eval("1 + 2")` 返回 `3`，`int y = 5; y` 返回 `5`，脚本文件最后一条语句不带分号也能执行（BeanShell 行为）。语句**中间**缺分号仍然报错（`int a = 1 int b = 2`） |
| 21 | 数组协变 | `Object[] a = new String[1]; a[0] = 1;` 抛 `ArrayStoreException`（JVM 行为）；脚本数组跨桥是**整块拷贝**，Java 侧改了不会回写 |
| 22 | `synchronized (x) { ... }` | 对标 Java：对 Java 对象/类字面量真正 `MonitorEnter` / `MonitorExit`（可重入、异常路径也释放），`Thread.holdsLock` 可见；null 抛 NPE、基本类型锁报错。字符串/装箱值/脚本对象没有稳定身份，退化为顺序执行。`MonitorExit` 的返回码不再用 `_` 忽略：块正常结束时把「`JNI MonitorExit failed (code N)`」作为错误返回，块内已有错误时保留原错误并在括号里附注，避免监视器泄漏后其他线程永久等待而不留任何线索 |
| 23 | `assert cond : msg` | **永远生效**（没有 `-ea` 开关），失败抛 AssertionError；别用 assert 做业务校验 |
| 24 | `module-info.java` | 解析后被忽略；`package` 必须是第一条语句（见第 6 章） |
| 25 | 注解 | 只有语法层，运行期不保留，反射读不到；`@interface` 声明也只是形式 |
| 26 | 匿名内部类 | 已实测支持三类父类型：① 接口（`new Runnable() { public void run() {...} }`、`new IntSupplier() {...}`）；② 脚本抽象类（`abstract class Shape { abstract int area(); }` 后 `new Shape() { int area() {...} }`）；③ 非 final 的 Java 类，抽象或具体都行，可带构造器实参（`new java.util.AbstractList() {...}`、`new ArrayList<String>(4) { public boolean add(String x) { return super.add("[" + x + "]"); } }`、`new Object() {...}`）。类体里可以声明字段、读写外部变量、调用外部脚本函数、用 `super.m()` 调 Java 父类的方法；实例可以传给 Java 方法（如 `Collections.max(a)`），Java 调用到的重写方法会回到脚本。未验证：构造器执行期间调用被重写的方法、宿主应用自己的类作为父类、父类的 protected / 包内方法。类名见 #28d |
| 27 | 整数字面量 | 十进制 `int` 字面量超过 `2147483647` 报 `Parse error: integer number too large`（`long x = 2147483648;` 同样报错，与 Java 一致，要写 `2147483648L`）；`-2147483648` 合法；十六/八/二进制字面量按 32 位回绕（`0x80000000` 是 `-2147483648`） |
| 28 | `Math.min` / `Math.max` | `int` / `long` / `float` / `double` 四个重载都在 Rust 内直接算，语义与 Java 一致：任一实参 NaN 则结果为 NaN，`-0.0` 严格小于 `+0.0` |
| 28a | 接口 / `@interface` 的初始化块 | 一律报 `Parse error: initializer block not allowed in interface`（或 `annotation type`）；接口的 `static { }` 也非法，静态字段初始化写在字段声明里（对标 Java） |
| 28b | 嵌套类型的 `sealed` 校验 | `class Outer { sealed interface S permits C {} ... }` 与顶层同样校验：子类型必须 final/sealed/non-sealed、`permits` 必须列出同层直接子类型、`non-sealed` 必须有 sealed 父类型；枚举常量匿名类体（`RED { ... }`）不参与校验 |
| 28c | 基本类型数组的元素转换 | 数组带组件类型时（`new int[]{...}`、`new double[]{...}` 等）元素按严格转换：数值 / `char` / `boolean` 之间可互转，`String`、`null`、对象直接报 `cannot convert String to int`（组件类型不同名字相应变化），**不会**像以前那样静默变成 `0`。对标 Java：`new int[]{"x"}` 本来就不该编译通过 |
| 28d | 匿名内部类命名 | 类名是 `Base$序号`，序号是进程内单调递增的原子计数。溢出（`usize::MAX` 次匿名类）时报 `Parse error: anonymous class counter overflowed`，而不是回绕成重复的 `Base$0` 覆盖旧类。实际不可达，属防御性处理 |
| 28e | 静态初始化块里的流程跳转 | `static { return; }` 报 `return/break/continue not allowed in a static initializer`，并带 `at 类名.<clinit>` 位置（Java 同样拒绝，以前 Flow 被静默丢掉）。实例初始化块此前已有同样检查 |
| 28f | 顶层 `yield` | `yield` 只能在 switch 表达式里供值：写在 switch 语句里报 `yield only allowed in a switch expression`；顶层直接写 `yield x;` 报 `yield outside of a switch expression`（以前会一路传到 `run_file` 被静默丢弃，脚本看起来正常结束） |
| 28g | 类名探测缓存 | 类型检查里「这个名字是不是 Java 类」（`java::is_class`，要经 Kotlin 反射逐包探测）的结果按类名缓存，**否定结果也缓存**：`is_known_class`、泛型参数查询、通配导入展开、赋值兼容性判断共用同一份缓存，一次检查中同名类只问一次。以前每次方法调用、每个操作数类型比较都要重新探测一轮 |
| 28h | 枚举 `valueOf` 未知常量 | `Color.valueOf("BLUE")` 找不到常量时报 `java.lang.IllegalArgumentException: No enum constant Color.BLUE`（嵌套枚举按 `Outer.Inner` 显示），不再静默返回 `null` 把错误推到远处变成 NPE；实参为 `null` 报 `java.lang.NullPointerException`（同 `Enum.valueOf`） |
| 28i | `String.lastIndexOf(String, int)` | 支持 `fromIndex`：`fromIndex < 0` 直接返回 `-1`；搜索起点取 `min(fromIndex, length - 子串长度)`，空串在 `fromIndex >= length` 时返回 `length`；索引按码点计数，与 `indexOf` 保持一致 |
| 28j | `Character.compareTo` 实参 | 只接受字符（`Character`），`'a'.compareTo(1)` 报 `Character.compareTo requires a Character argument`；对标 `Character.compareTo(Character)`，Java 里 int 不会隐式转成 Character（以前 Int 被直接当成码点参与比较） |
| 28k | try-with-resources 的 close 异常 | 完全按 JLS 14.20.3 处理：body 抛异常时，逆序关闭的每个资源抛出的异常都通过 `Throwable.addSuppressed` 挂到 body 异常上（不再被丢掉）；body 正常时第一个 close 异常成为主异常，后续 close 异常 suppressed 到它上面；多个资源中某个 init 失败时，**已声明**的资源照常逆序关闭，close 异常 suppressed 到 init 异常。真机验证：`close:c/b/a` → `sup:3` 顺序为 `close-c, close-b, close-a` |
| 28l | `new Foo` 缺参数列表 | `new Foo` / `new java.lang.String;` 报 `Parse error: expected LParen, found ...`，与 Java 语法一致（类实例创建必须带 `()`，匿名类体挂在 `()` 之后；数组创建走 `new T[]{...}`）。`new Foo()`、`outer.new Inner()` 不受影响 |
| 28m | 构造器里的 `return value;` | 按 JLS 14.15，构造器只能写 `return;`：`A() { return 5; }` 报 `return value not allowed in a constructor`（类型检查阶段拦截，任何 eval 入口都生效）。普通方法返回值、构造器里的 `return;` 与 `if (c) return;` 均不受影响 |
| 28n | 非枚举对象的 `__name` | `__name` 只属于枚举常量（初始化时与 `__ordinal` 一起写入）：普通脚本类即使声明或手工赋值 `__name`，`println(p)` / `p.toString()` 仍输出 Java 默认的 `类名@hash`；枚举常量仍输出常量名（`E.A` → `A`） |
| 28o | `ScriptHandle` 的跨会话比较 | 脚本对象 id 只在所属会话内唯一（取自实例指针低 48 位，跨会话可能撞车）：`ScriptHandle.equals` 与接口代理的 `equals` 分支都先比 `session`，跨会话直接返回 `false`，不再把别的会话的句柄交给解释器；同会话仍委托脚本 `equals`，`HashSet`/`HashMap` 里的自定义值相等不受影响 |
| 28p | `BshEngine.close()` 的 use-after-free | 句柄用 CAS 认领（`AtomicLong` 非 0 → 0），并发 / 重入 close 只有一个线程拿到销毁权。正常路径顺序为「`shutdown()` → `awaitTermination`（5 秒，超时 `shutdownNow()` 再等一轮）→ 确认终止 → `nativeDestroy`」；两轮都等不到就只 `Log.e` 放弃销毁（泄漏优于 UAF）。在脚本回调里重入 `close()`（当前线程就是工作线程）时不阻塞、直接交给 `rbsh-cleanup` 后台线程等工作线程退出后再销毁；`close` 被中断时同样交给后台线程，它最多等 30 秒。认领之后句柄即为 0，再 eval 返回 `RET_BAD_HANDLE` 错误码。销毁统一走 `NativeBsh.destroy`，与 `eval` / `setGlobal` / `defineFunction` / `hasFunction` 等入口共用同一把会话闸门，避免有调用方线程还在 native 里读写 `Session` 时被销毁（`close` 常在 UI 线程、而 `setGlobal` 可能在别的线程）。真机验证：close 阻塞 782ms 等 eval 跑完（`loop-done` 正常输出）后进程存活；close 之后再 eval 抛 `RejectedExecutionException`，不崩溃 |
| 28q | `nativeSuspend` 失败无反馈 | 改为返回 `jboolean`：摘帧 panic 时返回 `JNI_FALSE` 并 `Log.e("rbsh", ...)`。`releaseGate()` 收到 `false` 就**不解锁**、返回 0（等待方走超时），`reacquireGate(0)` 直接返回，因此 `nativeResume` 只会在摘帧成功后被调用。修复前 panic 被 `catch_unwind` 吞掉，帧留了一半而闸门照旧放开，等于重现缺陷 #1 的帧交错 |
| 28r | `exec_synchronized` 吞掉 `MonitorExit` 失败 | 退出监视器的返回值不再用 `let _ =` 丢弃：块内正常结束时把 `synchronized block finished but JNI MonitorExit failed (code N); monitor left locked for other threads` 作为错误返回；块内已出错时保留原错误并在括号里附注同一句。监视器泄漏会让其他线程永久拿不到锁，不能再无提示 |
| 28s | 脚本对象的 `synchronized` 只在单会话内有效（文档限制，未改语义） | `lock_monitor` 对脚本对象返回 `None`（没有稳定 Java 身份，新建对象当锁无意义），`exec_synchronized` 直接顺序执行 body：同一 `BshEngine` 内靠会话闸门互斥，跨会话（两个 engine）不成立——但脚本对象本就不能跨会话共享（id 只在会话内唯一，见 28o），因此可接受。两个用户容易踩的缺口：① 块内调用 `ui()` / `Thread.sleep` 等会让出闸门（`releaseGate`），这期间别的线程能进入同一会话的同步块，互斥临时失效；② 脚本对象经 `to_java` 交给 Java 时，`script_handle` **每次调用都新建** `ScriptHandle`，Java 侧 `synchronized (handle)` 锁的是这个代理对象，与脚本侧 `synchronized (obj)` 锁的不是同一个对象，两边不互斥；接口代理虽然按接口缓存（`scriptProxy`），同样不等于脚本对象的锁。要跨语言互斥，把锁对象从 Java 注入脚本，两边都锁同一个 Java 对象 |
| 28t | `super(...)` 越过中间层时中间层字段不初始化 | `find_ctor` 会沿继承链向上找到祖先构造器（构造器不继承，但这是引擎的宽松语义），所以 `class C extends B { C() { super(); } }` 里 `B` 只有 `B(int)` 时，`find_ctor(B, [])` 返回的是 `A()` 而不是 `None`——`invoke_default_ctor(B)` 根本不会执行，`B` 的字段初始化被整个跳过（实测 `class A{int a=1;A(){}} class B extends A{int b=2;B(int x){}} class C extends B{int c=3;C(){super();}} new C()` 得到 `a=1,b=0,c=3`）。修复：`exec_ctor_body` 的 `super(...)` 分支在 `exec_ctor` 返回后调 `init_skipped_fields(sup, o)`，把 `(o, sup]` 这段被跳过的层按父 → 子补一次；`this(...)` 分支与 `call_ctor_chain` 原本就有同样的补齐，`invoke_default_ctor` 的 synthetic 列表负责隐式 super 路径。真机 6 个用例（`new C()` 继承默认构造器、中间层无无参构造器、`this(...)` 委托、`new C(1)` 落到祖先、字段值、`super(1)` 命中祖父）全部 PASS，执行顺序日志为 `ABC` 而不是 `ABBC`，确认既不重复也不遗漏 |
| 28u | `? super` 下 `T[]` 形参的捕获比较 | 形参 `T[]` 捕获后是 `CAP#1[]`，`check_capture_arg` 原来把整个实参数组和通配符下界比，导致 javac 合法的 `Box<? super Number>` 收 `Integer[]` 被误报。改为数组形参且实参也是数组时**剥一维**再比组件类型（`Integer[]` → `Integer` <: `Number` 通过；`Object[]` → `Object` 不 <: `Integer` 报错）。`? extends X` 分支不变：javac 对 `CAP#1[]` 同样拒绝任何非 null 数组（`Integer[]` 也不可），只接受 `null`。`T[][]` 只剥一维。真机 5 用例（`? super Integer` 收 `Integer[]`、`? super Integer` 拒 `Object[]`、`? extends Number` 拒 `Integer[]`、`? extends Number` 收 `null`、`? super Number` 收 `Integer[]`）修复前 t1/t5 误报、修复后全部 PASS |
| 28v | body 失败且无 Throwable 时 close 异常消息丢失 | 脚本 `throw "x"` 只有消息没有异常对象（`keep_throwable` 只保留 `Value::Obj`），资源 close 再失败时没有主异常可挂 `addSuppressed`，旧代码把 close 错误整条丢掉；而且 `result` 只在 `result.is_ok()` 时才用 `primary_msg` 覆盖，body 已失败时拼进 `primary_msg` 也到不了 catch / 调用方。修复：没有主异常对象时把 close 错误以 `; suppressed: <msg>` 拼进主消息，并在 close 循环结束后统一用 `primary_msg` 覆盖 `result`（body 失败路径同样生效）。有异常对象时仍走 `addSuppressed`。真机 4 用例基线：p1（body+close 都 throw 字符串）只看到 `caught:body-fail`、PASS 变为 `caught:body-fail; suppressed: close-fail`；p2（body throw 真实异常，`s:1`）、p3（两个资源 close 失败，主异常 `c2` + `s:1`）、p4（body 正常、close 失败成为主异常）行为不变，修复后 4/4 PASS |

### 7.4 Java 互操作

| # | 事实 | 做法 |
|---|---|---|
| 27 | `BRIDGE` 类名、`JavaBridge` 方法名与签名、JNI 符号名都是硬编码 | 改包名/重命名桥会直接 `NoSuchMethodError`/`UnsatisfiedLinkError`；必须按 5.7 keep |
| 28 | 简单类名只兜底 31 个包 | `Toast`、`Handler`、`Log`、`Array`、`Method`、`Field` 可直接用；业务类、`R`、`BuildConfig` 要 `import` 或写全名 |
| 29 | `R` 里的 id 都是 int | 本仓库全 Compose，APK 里没有 `R$id`/`R$layout`；传统工程有，但 `R.id.xxx` 只是 int，操作 View 仍要自己拿 Activity |
| 30 | `Class.forName` 已特判为 App 的 classloader | `ClassLoader.loadClass`、`ServiceLoader` 等没特判，拿不到 App 类时自己传 loader |
| 31 | 反射受 ART 限制 | `Integer.value` 这类字段被裁掉，用 `intValue()`（桥会给出提示）；访问系统隐藏 API 可能被 non-SDK 拦截，脚本里 `catch` |
| 32 | 脚本类不是真 `Class` | 不能当 Java 形参、不能传给 `startActivity` 等 API；需要交给 Java 时用「接口 + lambda/脚本对象代理」，代理只能实现**接口**。要继承 Java 抽象类或具体类，用 `new SomeJavaClass(){...}`（宿主动态生成真实子类，见 5.6），或在宿主侧写 adapter 转发 |
| 33 | 脚本对象的 `equals/hashCode/toString` 会回调脚本 | 可以放进 `HashMap`/`HashSet`；但 `ScriptHandle` 注册表每次 eval 开头清空，跨 eval 再用会报 `script object is no longer valid` |
| 34 | 返回值转换 | Java 数组 → `Value::Array`（拷贝，`byte[]` 走整块快速路径，图片安全）；集合仍是 Obj，用 `size()`/`for` 迭代；`String` 走 CESU-8 解码，emoji 不会变 `?` |
| 35 | `null` 实参 | 能匹配任意引用类型；重载多时可能选到非预期那个，用 `(String) null` 这种强转明确类型 |
| 36 | Java varargs | 桥会按形参整理；脚本直接传多个实参，或直接传一个数组都可以 |
| 37 | `void` / `null` 返回值 | 赋值得到 null，`onResult` 不触发 |
| 38 | 数值装箱 | 传 `int` 给 `Object`/泛型形参会装箱成 `Integer`；此时 `==` 是引用比较，拆箱比较用 `intValue()` 或先赋给 int 变量 |

### 7.5 构建与发布

| # | 事实 | 做法 |
|---|---|---|
| 39 | Rust 侧改动必须重新交叉编译 | `powershell -ExecutionPolicy Bypass -File native\build-android.ps1`，产物写到 `app/src/main/jniLibs/{arm64-v8a,x86_64}/librbsh.so`；只改 Kotlin 则 gradle 直接编 |
| 40 | 三处硬编码：Rust 的 `BRIDGE` 常量、`Java_me_lengyu_rbsh_engine_NativeBsh_*` 符号名、`System.loadLibrary("rbsh")` | 换项目最省事的做法是保留 `me.lengyu.rbsh.engine` 包名；要改就三处一起改 |
| 41 | 只有 `arm64-v8a` / `x86_64` 两个 ABI | 其它 ABI 上 `isAvailable()` 为 false、`create()` 返回 null，UI 必须降级 |
| 42 | `minSdk 28`、`compileSdk 37`、JDK 17、NDK `27.2.12479018` | 低版本设备装不上；换 NDK 要同步改 `build-android.ps1` 里的路径与 linker |
| 43 | R8 默认关闭 | 开 R8 必须 keep 桥与反射用到的业务类（5.7），否则方法名被改写后脚本找不到 |
| 44 | `std::fs` 读不到 assets 里的压缩资源 | 脚本先复制到 `filesDir` 再传 `path`/`root`；`/sdcard` 还受分区存储限制 |

### 7.6 性能相关

| # | 建议 | 原因 |
|---|---|---|
| 45 | 热点循环尽量在脚本里算完，少来回调 Java | 每次 Java 调用都要 JNI + 重载匹配查表 + 装箱；纯脚本空循环约 227 万次/秒 |
| 46 | 长字符串拼接用 `StringBuilder` | `+=` 每轮产生新 String 和新的 JNI 全局引用 |
| 47 | 不要在循环里 new 大量 Java 对象并长期持有 | `Value::Obj` 持 `GlobalRef`，作用域结束才释放 |
| 48 | 大数据用 `setGlobal` 注入，不要拼进源码 | 拼源码会反复解析/类型检查，还容易被转义坑 |
| 49 | 一次 eval 跑完一段完整逻辑 | 每次 eval 有固定开销：建线程、清注册表、解析、类型检查 |

### 7.7 安全边界

| # | 事实 | 做法 |
|---|---|---|
| 50 | 脚本能力 = 宿主进程能力：可反射任意可见类、读写进程有权访问的文件、发起网络请求、调用系统 API | 本引擎**没有沙箱**。只 eval 可信脚本；不可信输入必须自己做白名单/裁剪 API |
| 51 | `setGlobal` 会把对象直接交给脚本 | 只暴露最小接口，不要把 Activity、数据库、密钥这类高权限对象整只注入 |

---

## 8. 其他重要内容

### 8.1 构建与产物

```powershell
# 1) Rust -> .so（需要 C:\mingw64\bin、NDK、rustup 目标 aarch64-linux-android / x86_64-linux-android）
powershell -ExecutionPolicy Bypass -File native\build-android.ps1

# 2) 打 APK
.\gradlew.bat :app:assembleDebug
.\gradlew.bat :app:assembleRelease

# 3) 宿主侧的纯 Rust 单测（parser / package 等，不需要设备）
$env:RUSTUP_TOOLCHAIN='stable-x86_64-pc-windows-gnu'; $env:PATH="C:\mingw64\bin;$env:PATH"
cargo test --manifest-path native\rbsh\Cargo.toml
```

- `build-android.ps1` 固定用 mingw 作为 host 工具链编译 build script / 过程宏（机器上没有 MSVC）；
- 两个目标分别链接 `aarch64-linux-android28-clang` / `x86_64-linux-android28-clang`；
- 产物路径就是 `app/src/main/jniLibs/<abi>/librbsh.so`，Gradle 自动打包；
- release 复用了 debug 签名（`signingConfig = debug`），可以直接覆盖安装已装的 debug 包。

### 8.2 实测数据（本机真机 V2166BA / Android 14，仅作量级参考）

| 场景 | 结果 |
|---|---|
| 跨桥优化前（每次调用都走反射 + 字符串查找） | ≈ 84,613 次/秒 |
| 跨桥优化后（静态内联 + 类名缓存 + 方法 ID 缓存） | ≈ 1,491,462 次/秒 |
| 纯脚本空循环 | ≈ 2,270,000 次/秒 |
| 连续 1000 次 `print` | ≈ 2 ms（攒批后） |
| 已验证可用的 JDK / Android 类 | 26 项常用类 + 10 项 lambda/stream 组合，清单见 2.6 |

优化后的瓶颈已经不在解释器主循环，而在「脚本必须调用 Java」的那些点上；纯计算脚本的比例越高，越接近空循环数据。

### 8.3 接入步骤（照做即可）

1. 拷贝 `native/rbsh`、`app/src/main/java/me/lengyu/rbsh/engine` 下的 6 个 Kotlin 文件、`native/build-android.ps1`；
2. 确认包名保持 `me.lengyu.rbsh.engine`（否则同步改 `BRIDGE` 常量与 JNI 符号名）；
3. 运行 `build-android.ps1` 生成 `.so`，确认 `jniLibs` 两个 ABI 都有文件；
4. `ndk.abiFilters` 加上 `arm64-v8a`、`x86_64`；
5. `minSdk >= 28`，JDK 17；
6. 实现 `BshHost`（三个回调，注意线程）；
7. `BshEngine.Companion.create(host)`（Kotlin 写 `BshEngine.create(host)`），判空；失败看 `BshEngine.Companion.loadError()`；
8. Activity `onCreate` 里 `JavaBridge.INSTANCE.attach(this)`（Kotlin 写 `JavaBridge.attach(this)`，要用 `activity()`/`ui()` 时）；
9. 后台线程 `engine.eval(src, path, root)`，按返回码 + `onError` 处理失败；
10. 退出时 `engine.close()`；
11. 如果开 R8，加 5.7 的 keep 规则；
12. 自测脚本：`print("ok")`、`1+1`、`import me.lengyu.rbsh.engine.JavaBridge; Toast.makeText((Activity) JavaBridge.activity(), "hi", 0).show();` 三条能跑通即接入成功。

### 8.4 怎么验证脚本行为（不用点手机）

本仓库的调试路径（release 不可 debuggable，用 debug 包）：

```powershell
adb install -r app\build\outputs\apk\debug\app-debug.apk
adb push myscript.java /data/local/tmp/
adb shell run-as me.lengyu.rbsh cp /data/local/tmp/myscript.java files/
adb shell am force-stop me.lengyu.rbsh
adb shell am start -n me.lengyu.rbsh/.MainActivity
adb logcat -d | Select-String "rbsh|EvalError|Parse error"
```

- 脚本目录在 `files/`，用 `run-as` 推进去；
- App 每次启动会重新读取并执行入口脚本，改完 `force-stop` 再启动即可；
- 需要看界面时用 `uiautomator dump` + 截图，不要靠盲点。

**按步骤断言的自检通道（仅 debug 包）。** debug 源集里有接收器 `ScriptProbe`，把一份带指令注释的用例文件推到手机后广播一次，引擎会在同一会话上逐步执行并输出通过情况：

```sh
adb push case.java /sdcard/Android/data/me.lengyu.rbsh/files/probe_case.java
adb shell am broadcast -a me.lengyu.rbsh.SCRIPT_PROBE -p me.lengyu.rbsh \
  --es path /sdcard/Android/data/me.lengyu.rbsh/files/probe_case.java
adb shell cat /sdcard/Android/data/me.lengyu.rbsh/files/script_probe.txt
```

用例文件的指令（每条独占一行，只对紧随其后的那一步生效）：

| 指令 | 含义 |
|---|---|
| `//@case <名称>` | 用例开始，名称必填；没有 `//@case` 时整个文件算一个用例 |
| `//@step` | 分段，各段在同一会话上依次执行 |
| `//@expect <文本>` / `//@expectNot <文本>` | 该步输出必须 / 不得包含的文本，可重复 |
| `//@expectErr <文本>` | 该步错误输出必须包含的文本 |
| `//@code <n>` | 该步期望的返回码，默认 0（解析或运行错误的步骤要写 `//@code 2`） |
| `//@cr` | 该步脚本的每一行以裸 `\r` 结尾（测行号） |
| `//@destroyAfter <ms>` | 用例开始后由另一线程延时销毁会话 |

结果写在 `script_probe.txt`，末行是 `TOTAL PASS` 或 `TOTAL FAIL` 以及 `pass=` / `fail=` 计数。用例文件放在仓库之外即可，不必提交。

### 8.5 已知未验证 / 风险项

| 项 | 状态 | 建议 |
|---|---|---|
| 匿名内部类的父类限制 | 不能继承 `final` 类（与 Java 一致）；继承其他 Java 类时运行期动态生成子类，首次使用需要几十毫秒 | 父类是接口或只需要一个方法时优先用 lambda |
| `module-info.java` 真实文件 | 解析器会跳过并忽略 | 不要依赖模块语义 |
| `sealed` / `permits` 的运行期约束 | 只做声明期校验 | 不要把它当安全边界 |
| 脚本类与 Java 类型系统互转 | 脚本类不是真 `Class` | 通过接口代理交给 Java |
| 注解运行期读取 | 不保留 | 用宿主注入配置代替 |
| 跨 eval 的脚本对象/方法引用代理 | 注册表每次 eval 开头清空 | 用脚本 lambda，或每轮重新创建代理 |
| 高并发 eval | 单会话串行 | 多会话实例 |

### 8.6 与 BeanShell 的差异速查

| 能力 | BeanShell | rbsh |
|---|---|---|
| 语法 | Java 子集 + 松散脚本 | Java 21 子集，静态类型检查更严（`typecheck` 先跑） |
| 变量跨 eval | 保留 | 保留（同一 `BshEngine`） |
| `print` | 不换行（默认） | **自动换行** |
| 语句末尾分号 | 可省略 | 输入结束处的语句可省略，语句之间仍然需要（见 7.3 #20a） |
| 对象 `==` | 引用比较 | 引用比较；但 String 是内容比较 |
| 脚本类 | 反射生成真 Class | 解释器内部类，不是真 `Class` |
| 沙箱 | 有（可配） | 无 |
| 性能 | 反射为主 | 静态桥 + 缓存，跨桥调用快一个量级 |
| 线程 | 单线程解释器 | 单会话串行 + 可重入闸门 + UI 线程桥 |

### 8.7 版本与兼容性

- 解释器语法按 Java 21 子集实现（record / sealed / switch 模式 / 文本块 / `instanceof` 模式等，见第 1 章）；
- Android 侧最低 API 28（NDK 链接 28），Kotlin/JDK 17；
- Rust 使用 stable 工具链，交叉编译依赖 NDK 27.2.12479018；
- 桥协议（`BRIDGE` 常量、JNI 符号、`typeTag` 常量）一旦改动，Rust 与 Kotlin 必须同步升级，不能只换其中一半；
- 本文所有行为描述对应本仓库当前代码（`native/rbsh/src/*.rs` 与 `app/src/main/java/me/lengyu/rbsh/engine/*.kt`），改动代码后请同步更新本文。

### 8.8 最小可用示例（完整）

```java
// 宿主侧（Java）。门面是 Kotlin 类：companion 要写 .Companion，object 成员要写 .INSTANCE。
public final class ScriptDemo implements BshHost {
    private BshEngine engine;

    void start(Activity activity) {
        JavaBridge.INSTANCE.attach(activity);
        engine = BshEngine.Companion.create(this);
        if (engine == null) {
            Log.e("rbsh", "load failed: " + BshEngine.Companion.loadError());
            return;
        }
        new Thread(() -> {
            int rc = engine.eval(
                "import me.lengyu.rbsh.engine.JavaBridge;\n" +
                "print(\"hello\");\n" +
                "Toast.makeText((Activity) JavaBridge.activity(), \"from script\", 0).show();\n" +
                "1 + 1"
            , null, null);
            if (rc != 0) Log.e("rbsh", "eval failed: " + rc);
        }, "script").start();
    }

    @Override public void onOutput(String text) { Log.i("rbsh", text); }
    @Override public void onError(String text)  { Log.e("rbsh", text); }
    @Override public void onResult(String text) { Log.i("rbsh", "result=" + text); }

    void stop() {
        if (engine != null) { engine.close(); engine = null; }
    }
}
```

预期日志：`hello`（`print` 自带换行）、Toast 弹出、`result=2`。



