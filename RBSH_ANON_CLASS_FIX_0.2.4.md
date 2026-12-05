# rbsh 匿名类/宿主子类修复单（0.2.4）

来源：对 `SubclassGen.kt` / `JavaBridge.kt` / `native/rbsh/src` 的只读审查，针对「匿名类继承宿主类」
这条链路的 3 个真实缺陷。**P1 两条是修 bug，P2 一条是能力补齐（不要求本轮做）**。
行号以 2026-12-01 的代码为准，动手前先按关键字重新定位。

## 0. 范围与约定

- 本单只改 **rust 仓**（`native/rbsh/src` + `app/src/main/java/me/lengyu/rbsh/engine`），
  不要动 QEdge 仓；QEdge 侧由冷雨按交接文档回灌。
- `interp.rs` / `java.rs` / `lib.rs` 改动需要重打 `.so`；`SubclassGen.kt` / `JavaBridge.kt` 只动 Kotlin。
- **回归基线**：QEdge 的 `rbsh_selftest` T1~T27 必须保持全 PASS（0.2.3 已验证 27/27）。
  本单新增用例建议在 rust 探针里先跑通，再由 QEdge 侧补 T28~T30。
- Kotlin 文件在 rust 仓与 QEdge 仓是分叉副本，**以 rust 仓为准**，回灌由 QEdge 侧负责。

---

## P1-1 方法表按「名字」做键，同名重载只命中最后一个

### 现象

匿名类里重写父类的同名重载方法时，两个重载都会调到**后注册的那个闭包**，参数类型对不上就直接报错，
或者静默执行错的分支。

```java
// 父类 qedge.bridge.Overloads 有 f(int) 和 f(String) 两个方法
qedge.bridge.Overloads o = new qedge.bridge.Overloads() {
    public void f(int x)    { log("int"); }
    public void f(String s) { log("str"); }
};
o.f(1);        // 期望 "int"
o.f("a");      // 期望 "str"，实际两个都走 "str"
```

### 根因（3 处，必须同时改）

1. **Rust 建表只按名字**
   `native/rbsh/src/interp.rs` `new_java_subclass()`（约 3127-3145 行）：

   ```rust
   for m in def.methods.iter().filter(|m| !m.is_static) {
       let id = self.new_lambda_id();
       ...
       table.insert(m.name.clone(), id as usize);   // ← 同名后者覆盖前者
   }
   ```

2. **Rust 查表只按名字**
   `native/rbsh/src/java.rs`（约 120-135 行）`set_subclass_methods` / `subclass_method`，
   以及 `lib.rs` `nativeSubclassCall`（约 339 行）把 JNI 传进来的 `method` 字符串直接查表。

3. **Kotlin 生成的方法体只把方法名发给宿主**
   `app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt` `emitOverride()`（约 308-335 行）：

   ```kotlin
   code.loadConstant(name, method.name)         // ← 只传名字
   ...
   code.invokeStatic(invoke, raw, token, session, name, self, args)
   ```

### 修法（两端约定同一个键）

键格式：`方法名 + "#" + 参数个数`（先解决绝大多数重载，成本最低）。

- Kotlin `emitOverride`：

  ```kotlin
  code.loadConstant(name, method.name + "#" + method.parameterTypes.size)
  ```

- Rust `new_java_subclass`：

  ```rust
  table.insert(format!("{}#{}", m.name, m.params.len()), id as usize);
  ```

- `java.rs` / `lib.rs` **不用改**：键仍是 `String`，查表逻辑不变。
- 注意：父类有抽象方法但脚本没实现时，键对不上会走「no longer attached」错误分支并返回默认值——
  这是现有行为，不要顺手改成 panic 或阻断。

### 残留限制（写进文档，不修）

同名字且**同参数个数、只有类型不同**的重载（`f(int)` / `f(String)` 参数个数都是 1）仍会冲突。
要彻底解决需要把键升级为 JVM 描述符（`f(I)V` / `f(Ljava/lang/String;)V`），
但 Rust 侧脚本类型名 → 描述符要做解析，风险和收益不成比例，本轮不做。

### 验证

在 `rbsh_selftest` 加一条：父类 `qedge.bridge.Overloads`（bridge.dex 里新增）提供
`f(int)` / `f(String)`，匿名类分别打不同标记，断言两次调用命中不同标记。

---

## P1-2 `collectOverrides` 的继承链边界停在 `java.lang.Object`

### 现象

匿名类里重写 `toString()` / `equals()` / `hashCode()` **完全不生效**，也不报错。

```java
Object o = new SomeHostClass() {
    public String toString() { return "anon-ok"; }
};
log(o.toString());   // 输出宿主类的 toString，不是 "anon-ok"
```

### 根因

`app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt` `collectOverrides()`（约 102-144 行）
两个循环都以 `Any::class.java` 为界：

```kotlin
var c: Class<*>? = parent
while (c != null && c != Any::class.java) { ... c = c.superclass }   // 第 116 行
...
while (c != null && c != Any::class.java) { ... }                    // 第 131 行
```

Kotlin 的 `Any::class.java` **就是** `java.lang.Object`，所以永远走不到 Object 的 `declaredMethods`。
`parent.methods` 里虽然有 `toString`，但第一段循环后面只收 `abstract` 方法，具体方法被过滤掉；
脚本点名的第二段循环又到不了 Object，于是既不生成 override，也不报错。

### 修法

两处边界都改成走到链尾：

```kotlin
while (c != null) { ... c = c.superclass }
```

安全性说明：
- 第一段 `nearest` 收进 Object 的方法（`toString`/`equals`/`hashCode`/`clone`/`finalize`）都是具体方法，
  后面的 `isAbstract` 过滤会把它们排除，**不会**无意生成覆盖；
- 第二段只在脚本**点名**时才收，所以只有脚本真写了 `toString` 等才会生成；
- `final` 方法（`getClass`/`wait`/`notify`）本来就有 `isFinal` 过滤，不受影响。

### 验证

匿名类重写 `toString()` 返回固定串，断言 `String.valueOf(o)` 等于该串；
再补 `equals`/`hashCode` 各一条。注意 `equals` 的形参是 `Object`。

---

## P1-3 父类包私有抽象方法：现在要到运行期才炸，改成生成期报错

### 现象

父类有 package-private 的 abstract 方法时，生成类不会实现它（`collectOverrides` 只收
public/protected），类本身又不标 abstract，结果是实例化后调用该方法才抛 `AbstractMethodError`，
堆栈指向宿主，极难定位。

```java
// qedge.bridge.PkgAbstract 里有一个包私有抽象方法 void hidden();
qedge.bridge.PkgAbstract p = new qedge.bridge.PkgAbstract() {
    // 就算写了 public void hidden() 也不算 override（跨包，父类那份没被继承）
};
```

### 根因

Java 语义：package-private 方法不被其它包的子类继承，因此生成类（在 `rbsh.gen` 包）无法实现它，
父类仍然 abstract。这不是引擎能绕过的，只能**提前说清楚**。

### 修法

`SubclassGen.collectOverrides()` 收完 `nearest` 后，在 abstract 过滤里加一条：

```kotlin
for ((key, m) in nearest) {
    if (!Modifier.isAbstract(m.modifiers)) continue
    if (!Modifier.isPublic(m.modifiers) && !Modifier.isProtected(m.modifiers)) {
        throw UnsupportedOperationException(
            "${parent.name} has a package-private abstract method " +
                "${m.name}(${m.parameterTypes.joinToString(",") { it.name }}) " +
                "which a subclass outside its package cannot implement; " +
                "construct it in a host adapter instead"
        )
    }
    ...
}
```

报错信息要能直接指导用户改用宿主转接函数，而不是只说「不能继承」。

### 验证

bridge.dex 加 `qedge.bridge.PkgAbstract`（含包私有 abstract 方法）。
断言脚本加载/实例化时报上述明确异常，而不是 `AbstractMethodError`。

---

## P2 `super.xxx()`（能力补齐，本轮可不做）

### 现状（3 处缺口）

1. `JavaBridge.makeSubclass()`（约 642-644 行）收到非空 `superSlots` 直接抛
   `UnsupportedOperationException("super slots are not supported yet (P2)")`；
2. `SubclassGen.emitOverride()` 没有生成任何 `invokeSuper` 通路，生成类无法回调父类实现；
3. `interp.rs` `call_super_method()`（约 5374-5399 行）只查 `self.classes`（脚本类链），
   `$anon` / 命名脚本类的 `java_handle` 这条路径没有分支，直接报 "the superclass has no method"。

### 建议分三步

1. **DexMaker 侧**：`emitOverride` 为每个被重写方法额外生成一个公开转发方法，例如
   `public <ret> __rbshSuper$<name>$<arity>(<params>)`，方法体只有
   `code.invokeSuper(parentMethodId, null, self, *params)` + 返回。
   （DexMaker `Code` 有 `invokeSuper`，方法 id 用 `parentId.getMethod(...)` 取。）
2. **Kotlin 桥接**：`makeSubclass` 的 `superSlots` 改为「允许的 super 方法名集合」，
   不再直接拒绝；对外暴露 `callSuper(instance, name, args)` 的静态入口。
3. **Rust**：`call_super_method` 增加分支——`this` 是 `ScriptObj` 且 `java_handle` 非空时，
   先按 `(name, 实参)` 在脚本类自己的 `def.methods` 里定位重载，再经 JNI 调
   `__rbshSuper$...`；找不到才报错。

### 优先级理由

真正常用且**必须**调 super 的宿主类主要是 `WebViewClient`（`shouldOverrideUrlLoading` 要
`return super...`），目前已被 `setWebViewClient` 转接函数覆盖。其余监听器/回调类基本不要求调 super。
所以排在 P1 之后，等有插件真实需要再做。

### 关联

同一条链上的「命名类 `extends` 宿主类 + 自声明构造器」（`interp.rs` 约 2351-2358 行直接报错）
依赖 `super(...)` 的构造器串联，属于同一块工作，建议一起设计，不要单独做。

---

## 明确不做（避免过度设计）

| 场景 | 结论 |
|---|---|
| 匿名类访问父类 package-private **成员/字段** | 不做。Java 运行期包 = (ClassLoader, 包名)，生成类换了 loader，就算同名包也不是同一个运行期包；绕法只有把生成 dex 注入宿主 loader，版本敏感 |
| 父类只有 private / package-private **构造器** | 不做。子类必须能访问到一个 super 构造器，这是 Java 语义 |
| 非静态内部类（`outer.new Inner()`） | 暂不做。需要语法层支持 + 外部实例注入，等真实用例 |
| 匿名类里的 `static` 方法 | 保持忽略（现在就是静默丢弃），不需要新增报错 |

---

## 已知行为（不要动）

- 主线程回调抢不到闸门时：void 方法 `postDelayed` 重试（结果丢弃、方法体会再执行一次），
  非 void 方法拿默认值。这是 QEdge 侧 `subclassInvoke` / `scheduleSubclass` 的既有设计，
  高频 getter（如 `Adapter.getItemCount`）因此不适合直接匿名继承——文档已提示用转接函数。
- 构造器执行期间父类回调：方法表为空，返回默认值并走 `onError` 日志，不要改成抛异常打断构造。

---

## 已修记录（2026-12-01，rust 仓）

### 代码改动（3 处，P1-1/P1-2/P1-3 全部落地）

| 文件 | 改动 |
|---|---|
| `native/rbsh/src/interp.rs` `new_java_subclass` | 方法表键改为 `format!("{}#{}", m.name, m.params.len())` |
| `app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt` `emitOverride` | `code.loadConstant(name, method.name + "#" + method.parameterTypes.size)` |
| 同上 `collectOverrides` | 两处继承链边界改为 `while (c != null)`；abstract 过滤新增包私有抽象方法抛 `UnsupportedOperationException`（含 `construct it in a host adapter instead`） |

`java.rs` / `lib.rs` 未改（键仍是 `String`）。

### 产物

- `librbsh.so`（arm64）：1,210,600 B，SHA256 `D94DEDA919E797FB4F6EE9910735AB927703F0422000614FB9349D3682299C28`
- rust 探针 `SubclassProbe.kt` 新增 3 条用例：`fix-p11-overload-arity`、`fix-p12-object-methods`、`fix-p13-pkg-private-abstract`
  （P1-3 的父类 `me.lengyu.rbsh.ProbePkgAbstract` 放在 `app/src/debug/java`，Kotlin 没有包级私有）

### QEdge 回灌清单（已同步，编译通过）

| 文件 | 动作 | 说明 |
|---|---|---|
| `app/src/main/java/me/lengyu/rbsh/engine/SubclassGen.kt` | 覆盖 | 0.2.4 三处改动；`JavaBridge.kt` 与 rust 侧一致，未动 |
| `app/src/main/jniLibs/arm64-v8a/librbsh.so` | 覆盖 | 1,210,264 → **1,210,600** |
| `rbsh_selftest/main.java` | 改 | 新增 T28（重载 arity）、T29（Object 方法）、T30（包私有抽象报错）；汇总改 0.2.4 / 30 条 |
| `app/src/main/java/me/lengyu/qedge/selftest/PkgAbstract.java` | 新增 | T30 用的包私有抽象父类，验证完可删 |

`BshEngine.kt`（QEdge 本地分叉）未动。

### 验证状态（真机已验收，2026-12-01）

- rust / QEdge 两侧 `assembleDebug` 均 BUILD SUCCESSFUL；
- rust 探针 `files/subclass_probe.txt`：`CASES PASS (31/31)`、`BRIDGE PASS (4/4)`、`CALLBACK PASS (1/1)`；
  新增三条均 `ok=true`：
  - `fix-p11-overload-arity` → `add(Object)` / `add(int,Object)` 分别命中；
  - `fix-p12-object-methods` → `anon-ok` / `hashCode=42` / `equals=true`；
  - `fix-p13-pkg-private-abstract` → `UnsupportedOperationException: me.lengyu.rbsh.ProbePkgAbstract has a package-private abstract method hidden() ... construct it in a host adapter instead`；
- QEdge 自检（首次加载 + 菜单重跑）两轮均 `RBSH自检 0.2.4 PASS=30 FAIL=0`，T1~T27 无回归，
  T28~T30 与 rust 探针同源通过。

### 已知残留

同参数个数、仅类型不同的重载（`f(int)` / `f(String)`）仍共用 `name#arity` 键，本轮不做 JVM 描述符键。
