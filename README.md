# RustBeanShell

Android 上的 BeanShell 脚本工具：解释器用 Rust 从零实现（约 2 万行，无第三方解释器依赖），通过 JNI 嵌入 Kotlin / Jetpack Compose 编写的 Material 3 编辑器，可在手机上直接编写并运行 Java 风格脚本、调用任意 Java / Android API。

| 项目 | 说明 |
|---|---|
| 应用 | Kotlin · Jetpack Compose · Material Design 3 |
| 引擎 | Rust（词法 → 递归下降解析 → 类型检查 → 树遍历解释） |
| 通信 | JNI，Rust 通过 `JavaBridge` 反射调用 Java，Java 代理回调脚本闭包 |
| 系统要求 | Android 9.0（API 28）及以上，arm64-v8a / x86_64 |

## 功能

### 应用

- **脚本编辑器**：行号、语法高亮（关键字 / 字符串 / 注释）、不折行横向滚动，顶栏一键切换脚本
- **脚本管理**：新建、重命名、删除、保存，脚本以 `.java` 文件保存在应用私有目录，`package a.b;` 自动对应子目录
- **输出面板**：可拖动调整高度，区分普通输出 / 返回值 / 状态 / 错误四种类型着色，支持一键复制、清空
- **会话保持**：多次运行共用同一个解释器会话，变量和函数在运行之间保留；可随时「重置会话」
- **主题**：跟随系统 / 浅色 / 深色三选一，设置会记住
- **运行状态**：运行中显示计时，出错时状态栏直接标红

### 语言（Java 21 子集 + BeanShell 风格）

- 语句：`var`、`if/else`、`while`、`do-while`、`for`、增强 `for`、`switch`（含 `yield` 与模式匹配）、`try/catch/finally`、try-with-resources、`throw`、`assert`、标签 `break/continue`、`synchronized`、`import` / `import static`、`package`
- 声明：BeanShell 风格无类型函数 `add(a, b) { return a + b; }`，Java 风格方法、`class` / `interface` / `enum` / `record`、泛型（运行期擦除）、`static` / `final` / `abstract` / `default`、构造器重载、可变参数、嵌套类
- 表达式：全部算术 / 位 / 比较 / 逻辑运算、`instanceof` 模式绑定、强转、`new`、多维数组、lambda、方法引用、匿名内部类、文本块
- 内建：`print` / `println`、`eval`、`this.getInterface(X.class)`、`this.interpreter`
- Java 互操作：直接 `import` 并调用任意 Java / Android 类；lambda 可传给 Java 函数式接口；通过 DexMaker 生成真实子类，支持 `new JavaClass() { ... }` 式匿名继承

## 架构

```
┌─────────────────────────── Android App (Kotlin) ───────────────────────────┐
│  Compose UI  ──►  ShellViewModel  ──►  BshEngine  ──►  NativeBsh (JNI 声明) │
│                                           │                 │
│                 JavaBridge ◄──────────────┴─────────────────┤ (反射 / 代理) │
└─────────────────────────────────────────────────────────────┼──────────────┘
                                                              ▼
┌──────────────────────────── librbsh.so (Rust) ─────────────────────────────┐
│  lexer.rs → parser.rs → ast.rs → typecheck.rs → interp.rs (Session)         │
│                                            java.rs ──► JNI 调 JavaBridge    │
└─────────────────────────────────────────────────────────────────────────────┘
```

- Rust 侧不做反射，所有 Java 调用都经 JNI 转给 Kotlin 侧的 `JavaBridge`（类解析、方法 / 字段调用、构造、`Proxy`、DexMaker 子类）。
- Java 回调脚本（lambda、接口实现、子类方法）时，反向进入 `nativeLambdaCall` / `nativeScriptCall` / `nativeSubclassCall` 执行。
- 会话以句柄表示，所有入口经同一把锁串行化；销毁后的旧回调自动成为空操作。

## 目录结构

```
app/src/main/java/me/lengyu/rbsh/
├── MainActivity.kt          # 入口，挂载 JavaBridge 并载入 Compose 界面
├── ShellViewModel.kt        # 运行、脚本管理、控制台、主题状态
├── script/ScriptStore.kt    # 脚本文件读写、重命名、删除、示例安装
├── engine/                  # JNI 声明、引擎门面、Java 反射桥、DexMaker 子类生成
└── ui/                      # Compose 界面、语法高亮、图标、主题
app/src/main/assets/samples/  # 内置示例脚本
app/src/main/jniLibs/        # 预编译的 librbsh.so（arm64-v8a / x86_64）
native/rbsh/src/             # Rust 解释器源码
native/build-android.ps1     # 交叉编译脚本
```

## 快速开始

### 直接运行

1. 用 Android Studio 打开项目（Gradle 同步会自动完成）。
2. 连接 Android 9 及以上的设备，直接 Run。仓库已包含预编译的 `librbsh.so`，无需 Rust 环境。

### 重新编译引擎

需要 Rust stable、Android NDK `27.2.12479018`，以及 `aarch64-linux-android`、`x86_64-linux-android` 两个 target：

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
powershell -ExecutionPolicy Bypass -File native\build-android.ps1
```

脚本会把产物复制到 `app/src/main/jniLibs/<abi>/librbsh.so`，之后重新构建 App 即可。

## 示例

```java
// 内置示例 loop.java（节选）
int[] nums = { 3, 1, 4, 1, 5, 9, 2, 6 };
int total = 0;
for (int n : nums) { total += n; }
print("sum = " + total);

int fib(int n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
print("fib(10) = " + fib(10));
```

```java
// 调用 Android API：宿主 Activity 通过 JavaBridge.activity() 获取，UI 操作要包在 JavaBridge.ui(...) 里
import android.widget.Toast;
import me.lengyu.rbsh.engine.JavaBridge;

var act = JavaBridge.activity();
JavaBridge.ui(() -> Toast.makeText(act, "Hello from Rust!", Toast.LENGTH_SHORT).show());
```

内置示例：`hello.java`、`java_api.java`、`loop.java`，首次启动时自动安装到脚本目录。

## 已知限制

- 脚本死循环无法中断：`eval` 为同步阻塞调用，运行中只能强制停止应用。
- 脚本中定义的类不是真实 JVM 类，`Class.forName` 查不到；需要被 Java 侧识别时请使用匿名类或 DexMaker 子类。
- 不支持字符串模板 `STR."..."`、未命名变量 `_`、隐式类 `main`。
- 没有沙箱：脚本拥有应用全部权限，请勿运行来源不明的脚本。
- 没有断点调试，仅支持输出与错误堆栈。

## 调试自检

Debug 构建提供自检入口，可在真机上验证匿名继承、`getInterface` 与宿主 ClassLoader：

```powershell
adb shell am broadcast -a me.lengyu.rbsh.SUBCLASS_PROBE -p me.lengyu.rbsh
adb shell cat /data/data/me.lengyu.rbsh/files/subclass_probe.txt
```

## 文档

- [RBSH_ENGINE_GUIDE.md](RBSH_ENGINE_GUIDE.md) — 引擎能力清单（支持 / 不支持项）
- [RBSH_SUBCLASS_BRIDGE.md](RBSH_SUBCLASS_BRIDGE.md) — DexMaker 子类桥接说明
- [RBSH_ENGINE_FIXLIST.md](RBSH_ENGINE_FIXLIST.md) — 问题修复记录
- [rbsh-性能优化.md](rbsh-性能优化.md) — 性能优化记录

## 许可证

仓库暂未附带开源许可证，在添加前默认保留所有权利。
