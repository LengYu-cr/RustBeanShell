# rbsh 使用文档

Rust 实现的 BeanShell 风格脚本引擎，运行在 Android 上。脚本可以直接 `import` / `new` / 调 Java 与 Android API，也能在主线程弹 Dialog、Toast 等 UI。

- 版本：0.1.0
- 最低 API：28
- ABI：`arm64-v8a`、`x86_64`
- 引擎实现：Rust（`librbsh.so`）+ Kotlin 门面
- 脚本语言：Java 风格语法子集 + Java 互操作

---

## 1. 快速开始

```kotlin
val host = object : BshHost {
    override fun onOutput(text: String) = print(text)
    override fun onError(text: String) = println("[错误] $text")
    override fun onResult(text: String) {}
}

val engine = BshEngine.create(host) ?: error("librbsh.so 未加载: ${BshEngine.loadError()}")
engine.eval("""
    print("Hello from script");
    int a = 40;
    print("a + 2 = " + (a + 2));
""".trimIndent())
engine.close()
```

`eval` 返回 `0` 表示成功，非 `0` 表示脚本失败；错误文本已经通过 `host.onError` 回调。

---

## 2. 接入其他项目

### 2.1 需要复制的东西

| 来源 | 目标 |
| --- | --- |
| `app/src/main/java/me/lengyu/rbsh/engine/` 下 4 个 Kotlin 文件 | 你的 `src/main/java/me/lengyu/rbsh/engine/` |
| `app/src/main/jniLibs/arm64-v8a/librbsh.so` | 你的 `src/main/jniLibs/arm64-v8a/` |
| `app/src/main/jniLibs/x86_64/librbsh.so`（模拟器需要） | 你的 `src/main/jniLibs/x86_64/` |

4 个 Kotlin 文件：

- `BshEngine.kt` — 对外门面（create / eval / close）
- `BshHost.kt` — 输出与错误回调接口
- `NativeBsh.kt` — JNI 声明 + `LambdaHandle`
- `JavaBridge.kt` — Rust 与 Java 反射之间的唯一通道（**必需**，Rust 会按类名调用它）

不需要复制 `ScriptStore.kt` / UI / ViewModel，那些只是本项目的示例宿主。

### 2.2 包名不能随便改

Rust 侧按固定符号导出：

```
Java_me_lengyu_rbsh_engine_NativeBsh_nativeCreate
Java_me_lengyu_rbsh_engine_NativeBsh_nativeEval
Java_me_lengyu_rbsh_engine_NativeBsh_nativeLambdaCall
Java_me_lengyu_rbsh_engine_NativeBsh_nativeDestroy
```

并且 `java.rs` 里以字符串 `me/lengyu/rbsh/engine/JavaBridge` 查找桥接类。所以：

- **推荐**：保持 Kotlin 包名 `me.lengyu.rbsh.engine`，直接复制即可用。
- 若必须换包名：同步修改 `native/rbsh/src/lib.rs` 的导出函数名与 `native/rbsh/src/java.rs` 的 `BRIDGE` 常量，然后重新编译 `.so`。

### 2.3 可选：接入 UI 桥

只有脚本里要弹窗 / 操作 UI 时才需要。在你自己的 Activity 里安装上下文：

```kotlin
class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        JavaBridge.attach(this)   // 之后脚本可用 JavaBridge.activity()
    }
}
```

`attach` 是 Kotlin 方法；Java 宿主写成 `JavaBridge.INSTANCE.attach(this)`。

### 2.4 grable 配置

```kotlin
android {
    defaultConfig {
        minSdk = 28
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
    }
}
```

`.so` 放在 `src/main/jniLibs/<abi>/` 即可自动打包，不需要额外 CMake 配置。

### 2.5 从源码重新编译 `.so`

需要 Rust、Android NDK（本项目用 27.2.12479018）以及 Rust 的 Android target：

```bash
rustup target add aarch64-linux-android x86_64-linux-android
powershell -ExecutionPolicy Bypass -File native\build-android.ps1
```

脚本会把 `target/<triple>/release/librbsh.so` 复制到 `app/src/main/jniLibs/<abi>/`。

---

## 3. API

### 3.1 BshEngine

```kotlin
class BshEngine : Closeable {
    fun eval(script: String): Int
    override fun close()

    companion object {
        fun isAvailable(): Boolean
        fun loadError(): String?
        fun create(host: BshHost): BshEngine?
    }
}
```

- 一个 `BshEngine` 对应一个**长期存活会话**：多次 `eval` 之间变量、函数、导入都保留。
- 需要干净环境时 `close()` 后重新 `create()`。
- 非线程安全：同一实例不要并发 `eval`。本项目的做法是用 `running` 标志串行化。脚本回调（lambda、脚本对象）与 `eval` 之间由引擎内部的会话闸门串行化，宿主不需要额外加锁（见 §7.1）。
- `create` 在 `librbsh.so` 未打包时返回 `null`，原因看 `loadError()`。

### 3.2 BshHost

```kotlin
interface BshHost {
    fun onOutput(text: String)   // print / println 的原样输出（已带换行）
    fun onError(text: String)    // 语法错误、运行时异常
    fun onResult(text: String)   // 表达式结果，可为空实现
}
```

回调可能来自任意线程（脚本跑在什么线程，就回调在什么线程；脚本 lambda 被 UI 回调时会在主线程）。实现方需保证线程安全，例如用 `MutableStateFlow.update`：

```kotlin
private fun appendConsole(text: String) {
    _state.update { it.copy(console = it.console + text) }
}
```

### 3.3 JavaBridge（脚本可见）

脚本可以直接按类名调用：

| 方法 | 说明 |
| --- | --- |
| `JavaBridge.activity()` | 返回 `attach` 安装的 Activity（弱引用），未安装时为 `null` |
| `JavaBridge.ui(Runnable)` | 把动作切到主线程执行，**同步等待**完成，最长 10 秒；等待期间让出解释器闸门，主线程里的脚本代码可以正常回调 |

---

## 4. 在 Android 里运行脚本

脚本一般放在后台线程跑，避免阻塞 UI；输出通过 `StateFlow` 回流：

```kotlin
fun run(source: String) {
    viewModelScope.launch(Dispatchers.IO) {
        val startedAt = SystemClock.elapsedRealtime()
        var code = -1
        try {
            val e = engine ?: BshEngine.create(host).also { engine = it }
            if (e != null) code = e.eval(source)
        } catch (t: Throwable) {
            appendConsole("[异常] ${t.message}\n")
        } finally {
            appendConsole("[结束] code=$code, ${SystemClock.elapsedRealtime() - startedAt}ms\n")
        }
    }
}
```

会话复用与释放：

```kotlin
override fun onCleared() {
    engine?.close()
    engine = null
}
```

---

## 5. 脚本语法速览

核心写法在本项目真机验证过；下面是常用形态。

顶层脚本等价于一个实例方法体，`this` 指向脚本自身对象（打印为 `script`）：
`this.x` 读写顶层变量，`this.f()` 等价于调用顶层函数 `f()`。`super` 在顶层仍不可用。

```java
int g = 10;
void bump() { g = g + 1; }

print(this.g);   // 10
this.g = 20;     // 等价于 g = 20
this.bump();     // 等价于 bump()
print(this);     // script
```


```java
// 注释用 //
int a = 40;
String text = "rust bsh";
print("upper: " + text.toUpperCase());
```

```java
// 数组、增强 for、方法定义、异常
int[] nums = { 3, 1, 4, 1, 5, 9, 2, 6 };
int sum = 0;
for (int n : nums) {
    sum += n;
}

int fib(int n) {
    if (n < 2) return n;
    return fib(n - 1) + fib(n - 2);
}

try {
    int x = 1 / 0;
} catch (Exception e) {
    print("caught: " + e);
}
```

```java
// Java 互操作
import java.util.Date;
import java.util.ArrayList;

Date now = new java.util.Date();
ArrayList list = new ArrayList();
list.add("a");
list.add(1);
print("size = " + list.size());
```

```java
// lambda / 方法引用可以传给 Java 的函数式接口参数
// （完整示例见 §6 的 JavaBridge.ui(() -> { ... })）
String s = "abc";
print(s.toUpperCase());
```

已支持的互操作要点：

- `import` 单个类；`new` 构造器（含 `Map.Entry` 这类嵌套类）
- 静态方法、静态字段、实例方法、实例字段
- 全限定名直接调用静态成员：`java.lang.Integer.parseInt("12")`、`java.lang.Integer.MAX_VALUE`
- 脚本 lambda / 方法引用自动包装成 Java 函数式接口
- 脚本数组 ↔ Java 数组双向转换；Java 原地修改（`Arrays.fill`、`Random.nextBytes` 等）会回写到脚本数组
- 类字面量 `X.class` 得到真实 `java.lang.Class`（`int.class`、`char.class` 等基本类型同样可用）；数组类型也可写：`char[].class`、`int[][].class`、`String[].class`、`java.util.Map.Entry[].class`，可直接传给 `getMethod(...)`，且与 `Class.forName("[C")` 的结果相同
- 强转支持数组与基本类型数组：`(int[]) obj`、`(char[]) obj` 会校验并保留数组值
- 数组保留创建时的组件类型，赋值按 Java 协变规则校验：`Object[] a = new String[1]; a[0] = 100;` 抛 `java.lang.ArrayStoreException: java.lang.Integer`，多维数组逐层递归校验（`Object[][] g = new String[1][1]; g[0] = new int[1]` 同样抛错）；`null` 与合法元素正常写入
- 集合、`Iterable`、`Iterator`、`Map` 可被遍历 / 流式处理
- 数组也是 `Object`：`length` / `clone` / `toString` 之外还支持 `getClass()`、`hashCode()`、`equals()`。`getClass()` 优先用创建/字面量记录的组件类型，缺失时按元素推断并支持多维递归（`char[] chars = {'H','i'}` → `[C`，`int[][]` → `[[I`，混合或空数组按 `Object[]`）
- 数字字面量区分类型：`1` 是 `int`，`1L` 是 `long`，`1.0f` / `1.0F` 是 `float`，`1.0` / `1.0d` 是 `double`；表达式里出现 `long` 时结果提升为 `long`（`1L + 2` → `3`，装箱为 `java.lang.Long`）
- 二元数值提升与 Java 一致：任一侧是 `double` 就按 `double` 算（`1.0f + 1.0` → `double`），否则按 `float` 算（`1.0f + 1`、`1.0f + 1L` → `float`）
- 重载按实参类型择优：脚本方法、顶层同名函数、Java 方法与构造器都支持 `f(int)` / `f(long)` / `f(float)` / `f(Object)` 这类组合，`1L` 精确命中 `long` / `Long` 形参，`1.0f` 精确命中 `float` / `Float` 形参
- 数值实参与基本类型形参之间会自动拓宽/窄化，`char` 也参与数值重载：`Math.abs('A')` 走 `int` 版本得 `65`，`Math.max('A', 3)` 得 `65`，`Character.toUpperCase(97)` 得 `'A'`
- 反射调用同样做窄化：`Method.invoke(obj, 123L)` 匹配 `int` 形参时按 `intValue()` 转换，`Constructor.newInstance` 也一样
- 脚本类不区分可访问性：`Field` / `Method` / `Constructor` 的 `setAccessible`、`isAccessible`、`trySetAccessible` 恒为成功（`isAccessible` 返回 `true`），私有字段可直接 `get` / `set`，私有方法/构造器可直接 `invoke` / `newInstance`
- `Field` 支持基础类型专用读写：`getInt` / `setInt`、`getLong` / `setLong`、`getShort` / `setShort`、`getByte` / `setByte`、`getFloat` / `setFloat`、`getDouble` / `setDouble`、`getBoolean` / `setBoolean`、`getChar` / `setChar`（脚本类与 Java 类字段都可用）
- 枚举常量在反射里是 `public static final` 字段：`Status.class.getDeclaredField("OK")` 可拿到，`get(null)` 返回与 `Status.OK` 同一实例，`getDeclaredFields()` 也包含全部常量；脚本类上取不到字段时，`NoSuchFieldException` 的消息会带上类名与可用字段列表
- 脚本类可以被反射查到：`Class.forName("C")`（含带 `initialize` / `ClassLoader` 的二、三参形式）、`obj.getClass()`、`C.class` 都返回脚本类，`getDeclaredField` / `getDeclaredMethod` / `getDeclaredConstructor` / `isInstance` / `cast` 均可继续链式使用；脚本类没有真实 `Class`，`Array.newInstance(脚本类, n)` 会报明确的 `script class X has no real Class; cannot create an array with Array.newInstance`，而不是底层的「找不到类」
- Java 类的字段被 ART 裁剪时给出可操作提示：`Integer.class.getDeclaredField("value")` 仍抛 `NoSuchFieldException`（`catch` 语义不变），但信息变成 `Field "value" of java.lang.Integer was refactored by Android ART and is no longer exposed; use intValue() instead`；其他类（如 `Bundle.mMap`）取不到时提示先用 `getDeclaredFields()` 确认真实字段名，不再出现 `declaration of ... appears in core-oj.jar` 这类底层噪声
- 运行时错误会带上脚本调用栈：原始信息后面跟若干行 `    at 类.方法()`，由内向外排列（依次覆盖方法、顶层函数、构造器 `<init>`、实例初始化块、静态块 `<clinit>`）；跨 JNI 抛出的异常会转成真实的 `StackTraceElement`，Java / logcat 的栈顶是脚本函数而不是 JNI 帧
- `int` 运算严格按 32 位补码：溢出环绕（`Integer.MAX_VALUE + 1` → `Integer.MIN_VALUE`）、移位量 mod 32（`1 << 32` → `1`）、`>>>` 只在 32 位内零扩展（`-1 >>> 28` → `15`）；`long` 仍是 64 位（移位量 mod 64）
- 十六进制/二进制字面量无 `L` 后缀时按 32 位补码解释：`0xFFFFFFFF` 就是 `-1`，`0x80000000` 就是 `Integer.MIN_VALUE`；带 `L` 时按 64 位（`0xFFFFFFFFFFFFFFFFL` 是 `-1L`）

### 5.1 类、接口与枚举

脚本里可以声明类、接口、枚举、record、嵌套类，并支持继承与多接口实现：

```java
enum Color {
    RED("r") {
        public String label() { return "red:" + name(); }   // 常量匿名类体
    },
    GREEN("g");                                             // 普通常量

    private final String code;
    Color(String code) { this.code = code; }

    public String label() { return "base:" + code; }
    public String code() { return code; }
}

print(Color.RED.label());          // red:RED
print(Color.GREEN.label());        // base:g
print(Color.RED.getClass().getName());  // Color$1
print(Color.values().length);      // 2
print(Color.valueOf("RED").name());     // RED
print(Color.RED.compareTo(Color.GREEN));// -1
```

要点：

- 枚举常量的匿名类体（`RED { ... }`）是枚举的合成子类，类名依次为 `Color$1`、`Color$2`…，只对带类体的常量递增。
- 常量类体里可以覆写方法，也可以调用继承来的 `name()` / `ordinal()` / `compareTo()`；枚举构造器参数同样可用。
- `values()` / `valueOf()` 由解释器内置。
- 枚举 `switch` 的 case 标签既可写全名（`case Color.RED:`），也可像 Java 一样省略类名（`case RED:`）。
- 脚本类的 `getClass()` 返回脚本类引用（`Value::ClassRef`），`getName()` 得到 `Color$1` 这类脚本名，**不是**真正的 `java.lang.Class`。
- 类体里支持静态初始化块与实例初始化块，实例块与字段初始化按源码文本顺序交错执行（同 JLS 8.6）：

```java
class Demo {
    static final int CONST;
    static { CONST = 999; }        // 静态块：首次使用类时执行
    int a = 1;                     // 字段初始化
    { a = a + 10; }                // 实例块：晚于 a = 1
    int b = a + 100;               // b = 111
}

print(Demo.CONST);                 // 999
print(new Demo().b);               // 111
```

- 实例块里不能 `return` / `break` / `continue`（与 Java 一致）；静态块可读写本类静态成员。
- 泛型支持多重边界（`<T extends Number & Comparable<T>>`），类、接口、方法上的类型参数都可写 `&` 分隔的多个上界；类型实参需要同时满足**每个**上界，不满足时报「类型实参 X 不满足 T 的上界 Y」。

### 5.2 module-info

`module-info` 可以被解析但会被忽略（Android 上没有模块语义），因此直接粘 Java 21 源码不会因模块声明报错：

```java
module com.example.demo {
    requires java.base;
    exports com.example;
}

open module com.example.open {
    requires transitive java.util;
}
```

### 5.3 已知限制

- 注解只跳过不保留：`@Override` 等脚本侧注解不会进入运行时元数据，反射检测为 `false`。
- 脚本类没有真实类文件，`isRecord()` / `isSealed()` 等 `java.lang.Class` 元数据查不到。
- 脚本类泛型按擦除处理；Java 类的泛型签名可通过 `JavaBridge` 的 `typeParams` / `genericMethod` / `genericConstructor` / `genericField` 查询。
- 变量声明只对齐数值类型，不做引用类型转换：`long x = 5;` 得到 `Long`、`double d = 1;` 得到 `Double`、`float f = 2;` 得到 `Float`、`int i = 5L;` 在值放得下时收窄成 `Integer`（超出范围仍保留 `Long`，不会静默丢数据）；`Object o = 3;` 这类引用声明仍按装箱规则走。
- 声明得到的类型会被记住，之后的**赋值、复合赋值、自增自减**都按声明类型重新收口，不会退化成 `int`：
  `float f = 0; f = 1;` 之后 `f` 仍是 `Float`（`f / 4` 得 `0.25`），`long n = 5; n = 6;` 之后仍是 `Long`。
  方法形参（含构造器形参）、脚本类的实例字段与静态字段同样适用；`var x = 5; x = 6;` 因为是推断类型，不收口。
- `float` 是真正的 32 位精度，与 `double` 不通用：`0.1f == 0.1` 为 `false`；打印遵循 Java `Float.toString`（`0.1f` → `0.1`、`1.0f` → `1.0`、`1e-5f` → `1.0E-5`、`Float.MIN_VALUE` → `1.4E-45`）。
- record 组件同样按声明类型对齐：`record R(long v)` 的 `v` 构造后一定是 `Long`，紧凑/显式构造器写入的值也会被收口；因此 `equals`/`hashCode`/`toString` 与解构模式 `instanceof R(long n)` 都基于对齐后的值。
- 局部变量必须先初始化，`int x;` 之后直接读会被类型检查拒绝（与 Java 一致）。

### 5.4 报错格式

脚本错误统一用 Java / BeanShell 原版的英文文案，只有 UI 外壳（按钮、面板标题、`[错误]` / `[结束]` 标记）还是中文：

| 阶段 | 形态 | 示例 |
| --- | --- | --- |
| 词法 / 解析 | `Parse error at line N: ...` | `Parse error at line 3: Illegal character '#'`、`Parse error at line 7: expected ';', found '}'` |
| 类型检查 / 运行期 | `EvalError: ...` | `EvalError: Undefined variable: x`、`EvalError: No such function: foo` |
| Java 异常 | 原样的 `Throwable.toString()` | `java.lang.NullPointerException: cannot invoke length on null`、`java.lang.ArrayStoreException: java.lang.Integer` |

`eval()` 嵌套调用不会重复加 `EvalError: ` 前缀；脚本调用栈仍按行追加在原始信息之后：

```
EvalError: Undefined variable: x
    at inner()
    at outer()
```

---

## 6. 用脚本弹 UI 弹窗

脚本跑在后台线程，**所有 UI 操作必须放 `JavaBridge.ui(...)` 里**。下面这段是实测通过的最小示例：

```java
import me.lengyu.rbsh.engine.JavaBridge;
import android.app.Activity;
import android.app.AlertDialog;
import android.widget.Toast;

Activity act = (Activity) JavaBridge.activity();
print("activity: " + act.getClass().getSimpleName());
print("脚本线程: " + Thread.currentThread().getName());

JavaBridge.ui(() -> {
    print("UI线程: " + Thread.currentThread().getName());

    Toast.makeText(act, "来自 BeanShell 的 Toast", Toast.LENGTH_SHORT).show();

    AlertDialog dlg = new AlertDialog.Builder(act)
        .setTitle("BeanShell 弹窗")
        .setMessage("这个对话框完全由脚本构建")
        .setPositiveButton("好的", null)
        .create();
    dlg.show();
    print("弹窗已显示: " + dlg.isShowing());
});

print("脚本回到IO线程: " + Thread.currentThread().getName());
```

真机输出：

```
activity: MainActivity
脚本线程: DefaultDispatcher-worker-1
UI线程: main
弹窗已显示: true
脚本回到IO线程: DefaultDispatcher-worker-1
```

说明：

- `JavaBridge.ui` 是**同步**的：IO 线程会一直等到主线程的 lambda 执行完再继续，因此 UI 操作后的状态能立刻读到。
- 超时 10 秒抛 `IllegalStateException`，避免脚本无限挂起。
- 已经在主线程时直接执行，不会二次 post。
- lambda 里可以继续 `print`（会从主线程重入解释器），已验证不会崩溃。
- 链式调用可以跨行，`.` 开头的新行会续接上一条表达式。
- `setPositiveButton("好的", null)` 的 `null` 监听器不会自动关闭对话框，示例里用返回键关闭；需要点击关闭时传真正的监听器：

```java
new AlertDialog.Builder(act)
    .setTitle("确认")
    .setMessage("继续吗？")
    .setPositiveButton("继续", (d, which) -> print("点击了继续"))
    .setNegativeButton("取消", null)
    .show();
```

> `JavaBridge.activity()` 返回弱引用里的 Activity。只在当前页面存活期间使用，不要把它存到脚本的全局变量里长期持有。
> 如果你需要的不是 Dialog/Toast，而是直接操作 View，也同样把代码放进 `JavaBridge.ui(...)`。

---

## 7. 线程与生命周期

| 事情 | 线程 |
| --- | --- |
| `eval` | 调用方线程（本项目用 `Dispatchers.IO`） |
| `host.onOutput/onError/onResult` | 与当前执行线程一致，可能因回调切到主线程 |
| 脚本 lambda 被 Java 调用 | 取决于 Java 调用方（UI 事件通常是主线程） |
| `JavaBridge.ui { }` 内的代码 | 主线程 |

约束：

- `BshEngine` 同一实例不要并发 eval。
- `BshHost` 回调要线程安全。
- Activity 销毁后不要再通过脚本持有的 `activity()` 结果操作 UI。

### 7.1 跨线程回调如何排队

解释器状态（作用域栈、类表、全局变量）只有一份，所以**任何进入解释器的入口都会先拿会话闸门**：`eval`、脚本 lambda 回调、脚本对象回调三者互斥。这修正了此前「子线程 `Handler.post` 脚本回调与 eval 并发执行」在真机上偶发 `SIGSEGV` 的问题。

闸门在这些地方会**暂时让出**，让其他线程的回调得以执行：

- `JavaBridge.ui(...)` 等主线程执行期间（否则两边互等，主线程 ANR）；
- 脚本调用会阻塞的 Java 方法期间：`Thread.sleep` / `Thread.join` / `Object.wait` / `Future.get` / `CountDownLatch.await` / `Semaphore.acquire` / `BlockingQueue.take|put` / `Lock.lock` / `Condition.await` / `LockSupport.park*` / `Process.waitFor`。

因此这两种写法都能正常工作：

```java
// 1) 主线程执行，脚本等结果
JavaBridge.ui(() -> textView.setText("done"));

// 2) 投递到主线程，脚本阻塞等待它们跑完
Handler h = new Handler(Looper.getMainLooper());
for (int i = 0; i < 500; i++) h.post(() -> counter[0]++);
Thread.sleep(200);   // 睡眠期间回调会执行
```

注意：脚本**纯忙等**（死循环里不断读变量）时不会让出闸门，回调要等 eval 结束后才执行；脚本也**不要在忙等里等回调结果**，否则会等到超时。等待跨线程结果请用 `Thread.sleep`、`Future.get`、`CountDownLatch.await` 这类阻塞调用。

`JavaBridge.ui` 仍然是同步的（超时 10 秒），只是等待期间不再占着闸门。

---

## 8. 常见问题

**`librbsh.so` 未加载**

检查 `loadError()`，通常是 ABI 不匹配（设备 `arm64-v8a` 却只放了 `x86_64`）或没有放进 `jniLibs`。

**`找不到类: AlertDialog.Builder`**

先 `import android.app.AlertDialog;`，再写 `new AlertDialog.Builder(...)`；或直接写全限定名 `new android.app.AlertDialog.Builder(...)`。解释器会把首段命中 import 的类名补全成 `android.app.AlertDialog.Builder`，再按嵌套类解析。

**`没有可匹配的 xxx/2`**

实参个数或类型对不上。注意脚本里的 `int` 传给 `long` 形参可以自动拓宽，`null` 不能传给基本类型。

**弹窗没出现 / 报 `Only the original thread that created a view hierarchy can touch its views`**

UI 操作没放进 `JavaBridge.ui(...)`。

**Activity 为 `null`**

宿主没有调用 `JavaBridge.attach(this)`，或当前 Activity 已被回收。

---

## 9. Release / ProGuard

本项目 release 默认 `isMinifyEnabled = false`。如果你开启混淆，需要保留 JNI 与反射用到的类和方法名：

```proguard
-keep class me.lengyu.rbsh.engine.NativeBsh { *; }
-keep class me.lengyu.rbsh.engine.JavaBridge { *; }
-keep class me.lengyu.rbsh.engine.BshHost { *; }
-keep class me.lengyu.rbsh.engine.LambdaHandle { *; }
```

Rust 侧通过类名和方法名查找 `JavaBridge`，所以它的方法名也不能被混淆。

---

## 10. 本仓库的验证命令

```bash
# 1. 编译 .so 到 jniLibs
powershell -ExecutionPolicy Bypass -File native\build-android.ps1

# 2. 编译 APK
.\gradlew.bat :app:assembleDebug --quiet

# 3. 安装
adb install -r app\build\outputs\apk\debug\app-debug.apk
```

示例脚本在 `app/src/main/assets/samples/`，首次启动会复制到应用私有目录 `files/scripts/`。

---

## 11. 性能

### 11.1 实测数据

真机（arm64）跑 `bench.bsh`，每个场景 20 万次迭代：

| 场景 | 优化前 | 优化后 |
| --- | --- | --- |
| 整数运算 `arith` | 384 ms | 125 ~ 230 ms |
| 数组读写 `array` | 260 ms | 266 ~ 320 ms |
| 脚本函数调用 `func` | 524 ms | ~390 ms |
| 脚本对象字段 `field` | 333 ms | ~295 ms |
| Java 方法调用 `javacall` | 4004 ms | ~1620 ms |
| **合计** | **5532 ms** | **~2810 ms** |

`perf.bsh`（`StringBuilder.append` / `Stream` 两段式处理 / `ArrayList.add`）总耗时 6890 ms → ~3200 ms。

单次 Java 方法调用（含实参装箱与返回值拆箱）约 **8 µs**，优化前约 20 µs。以上数字随设备负载、温度有 ±20% 抖动，只用于看量级与相对变化。

### 11.2 脚本加载

21 KB 的脚本（本项目 `hello.bsh`）从解析、类型检查到执行完约 **2 ms**；两行脚本约 1 ms。也就是说**解析与加载不是瓶颈**，耗时主要来自解释执行热路径。

### 11.3 已做的优化（宿主无感知）

- **JNI 句柄缓存**：`JavaBridge` 的类引用、桥接方法 ID、8 种基础类型的装箱构造器与拆箱方法都只解析一次，之后直接复用；装箱用栈上 `jvalue` 缓冲，不再为每次调用开嵌套局部引用帧。
- **方法 / 构造器解析缓存**：按「类 + 方法名 + 实参个数」缓存候选重载集，并记住上次命中的那个重载；实参类型与形参严格一致时直接复用实参数组，跳过逐项装箱映射。
- **数组回写按需触发**：只有方法真的带数组形参时才检查并回写，普通调用没有额外开销。
- **解释器热路径**：变量赋值原地完成，不再先查后写；脚本函数与方法解析不再重复克隆类名，枚举判断只在方法名可能属于枚举时才做。
- **编译选项**：`.so` 以 `opt-level=3` + `lto = true` + `codegen-units = 1` 编译（`native/rbsh/Cargo.toml`）。

### 11.4 还能更快吗

当前最大的剩余开销是 Java 方法调用里 Kotlin 侧的反射分发（`Method.invoke`）。要再压一档需要绕开反射、由 Rust 直接持有 `jmethodID` 调用，属于较大的结构性改动，且会削弱脚本类 / 代理对象的通用性，目前没有做。
