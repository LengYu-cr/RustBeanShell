# rbsh 脚本加载性能修复（类名解析 / 检查期探测）

> 依据：`native/rbsh/src`（Rust）与 `app/src/main/java/me/lengyu/rbsh/engine`（Kotlin/JNI 桥）的实际代码与真机实测。
> 实测环境：V2166BA / Android 14（API 34），QEdge 宿主，30KB 自检脚本（T1~T30）。

## 1. 结论

| 阶段 | 修复前 | 修复后 | 降幅 |
|---|---|---|---|
| check（检查期） | 441~590 ms | 50~107 ms | -85% |
| exec（执行期） | 约 2.4 s | 84~247 ms | -92% |
| 单次脚本总耗时 | 约 2.5 s | 93~195 ms | 约 12~25 倍 |

连续 8 轮自检 `PASS=30 FAIL=0`，功能无回归。

## 2. 根因

`JavaBridge.resolveClass(name)` 对**任何**找不到的名字都会走兜底：31 个包前缀 × 2 个 ClassLoader
（引擎 loader、宿主 `FixClassLoader`）逐个 `Class.forName`。ART 上每次失败约 0.8 ms，
单个名字 50~180 ms。

30KB 脚本一次加载里，这类空转累计约 1.8~2.4 s，几乎就是全部 exec 时间。触发点有两类：

1. **执行期**：带包名但解析失败的名字（`qedge.bridge.System`、`com.Integer` 等），
   每个还额外逐包重试 120~180 ms。
2. **检查期**：脚本自身声明的类（`MyTask`）、函数体里 `import` 进来的类
   （`Bridge` / `Callback` / `UsesModule` / `Base` / `JavaBridge`）被当成「未知 Java 类」，
   各扫一轮兜底包，合计约 400 ms；而且每次重跑（新 loader）都要重扫。

## 3. 改动

### 3.1 类名解析（`JavaBridge.kt`）

- 简单名：先按原名查，再走兜底包；**小写开头**（局部变量/包名）直接跳过整轮扫描。
- 点分名：整体查（含 `$` 嵌套类转换）失败后，按「外层类 + 嵌套类」解析，
  **不再逐包前缀重试**。
- `fallbackMiss` 进程级负缓存：兜底包是 JDK / Android framework 的固定包，与插件 loader 无关；
  整轮扫不到的名字记下来，重跑时只复核一次裸名，省掉 60 多次 `Class.forName`。
  裸名本身仍每次校验，不影响 `loadDex` 后新增的类。

### 3.2 检查期（`typecheck.rs`）

- `expand_name` / `is_known_class`：先判脚本类；再按**显式通配导入**展开；最后才走 Java 兜底探测。
- 新增 `collect_nested_imports`：递归收集函数体 / 方法体 / 初始化块里的 `import`
  （脚本允许 `loadDex` 之后 `import`）。检查期把简单名展开成全限定名，直接跳过探测。
  顶层 import 优先，不改变既有映射。

### 3.3 重跑缓存（`JavaBridge.kt`）

`installHostClassLoader` 只清「名字 → Class」缓存（与 loader 绑定，含负缓存）；
以 `Class` 为键的反射表（方法表、构造器表、字段类型）保留，仅做 4096 条上限淘汰。
理由：Class 是 identity 键，换 loader 只会多出新键，不会串类；保留后重跑省掉
每个宿主类重新 `getMethods()` / `declaredMethods()` 建表的开销。

## 4. 残留开销（非引擎问题）

- 首次子类生成 `Thread#<init>` 约 58~64 ms（DexMaker 冷启动），之后每轮 1~8 ms。
- 宿主插件加载 `addMenuItem` / `findClass` 50~270 ms，属宿主侧。
- 用例固有开销：T4（`loadDex`）8~49 ms、T23（`clearClassCache`）8~22 ms。

## 5. QEdge 侧同步清单

| 文件 | 说明 |
|---|---|
| `app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt` | 与 rust 仓同名文件逐字节一致 |
| `app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt` | 同上 |
| `app/src/main/java/me/lengyu/rbsh/engine/NativeBsh.kt` | 同上（本轮未改逻辑） |
| `app/src/main/jniLibs/arm64-v8a/librbsh.so` | 由 rust 仓 `native/build-android.ps1` 构建后拷贝 |

重新构建：rust 仓 `powershell -File native\build-android.ps1` → 拷贝 so → QEdge `:app:assembleDebug` → `adb install -r`。

## 6. 备注

- 临时探针 `[jb]`、`[subgen]` 已移除；日志只保留引擎常驻的 `[timing]`
  （`bytes= parse= check= defs= exec=`）与插件侧 `[TIMING]`。
- 验证时必须看 `exec=` 与 `check=` 两项：本轮收益主要来自 `check` 与 `exec` 中的类名解析。
