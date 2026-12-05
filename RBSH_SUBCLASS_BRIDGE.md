# rbsh 匿名类继承桥接方案 v3.1（给引擎作者）

> 目标读者：rbsh 引擎（Rust）作者
> 配套读者：QEdge 宿主适配层实现者
> 结论先行：要让 `new Foo(args){ ... }` 支持 Java 抽象类/具体类，**dex 必须存在，但生成 dex 的代码放宿主侧**。Rust 侧改 4 处、新增 4 个桥 + 1 个反向 JNI。
> v3.1 = v3 + P0-0 实测回写（dexmaker 真实 API / 依赖坐标 / ProxyBuilder 取舍 / R8 现状），Rust 侧结论未变。

## 0. 版本变更

### v1 → v2

| 项 | v1 | v2 | 原因 |
|---|---|---|---|
| dex 生成位置 | Rust 自研 writer | **宿主**（dexmaker 或等价实现） | dex 格式（map_list / ULEB128 / checksum / signature）错误只在 ART 校验期炸，无法单测 |
| `InMemoryDexClassLoader` 的 parent | 父类 loader，null 时用 boot | **宿主 App loader**（必要时嵌套） | `ViewOutlineProvider` 的 `classLoader == null`，传 null 会退化成 boot loader，生成类看不见 `ScriptDispatcher` |
| 类名 | 含 `sessionHex` | 只由 spec 的 sha1 决定 | ART 类不可卸载，名字带会话 = 每会话新增类，与「复用」自相矛盾 |
| `supportsSubclass` | 有 | 删 | so 与 APK 同包发布；typecheck 期 `env` 可用 |
| 字段 side table | 宿主 `WeakHashMap` + 两个桥 | 删 | 字段应留在 Rust |
| 编译器 bridge 方法 | 生成 | 删 | 生成类非泛型、直接 extends 父类，按擦除签名各重写一次即可 |
| 主线程等待 | 同步等 3s | 复用 `tryEnterGate` / `scheduleLambda` | 主线程同步等闸门会 ANR，并与 `ui{}` 互等死锁 |
| 多 dex 拆分 | 有 | 删 | 一个 dex 只装一个生成类 |

### v2 → v3（本版修正）

| 项 | v2 的问题 | v3 的做法 |
|---|---|---|
| `this` 的承载 | 说「闭包 `this_obj: None`，调用时由 `this_stack` 提供」——**错**。`call_closure` 是 [`std::mem::replace(&mut self.this_stack, match this_obj { Some(v) => vec![v], None => Vec::new() })`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L2789-L2795)，`None` = **清空** `this_stack`，`Expr::This` 立刻报 "this is only available..." | `this` 统一用 `Value::ScriptObj(inst)` 承载，`ScriptInstance` 新增 `java_handle`；闭包注册推迟到 `makeSubclass` 之后 |
| 脚本字段的落点 | 说「字段留 Rust」但没说 `Value::Obj` 的 `this.f` 怎么查——`Value::Obj` 走 Java 反射，`ScriptInstance` 与它没有关联 | `this` 是 `ScriptObj` 时字段天然命中 [interp.rs:4666](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4666)；未命中再回落到 `java_handle` 反射。这就是**第 4 处改动** |
| token 与 handle | `ScriptDispatcher.invoke(long token, ...)` 没有 handle，但 JNI 写成 `nativeSubclassCall(handle, token, ...)`——自相矛盾；会话内单调 token 还会在旧实例 detach 竞态下串会话 | token 改**进程内全局单调**；生成类存 `__rbshToken` + `__rbshSession` 两个 long；native 侧校验 `token` 注册项里的会话与传入 handle 一致 |
| 宿主构建 | 没提 QEdge 离线、Gradle 缓存里没有 dexmaker / androidx | 新增 5.6「构建与依赖（离线）」，P0 前置依赖可用性验证 |

### v3 → v3.1（P0-0 实测回写）

只改宿主侧事实，Rust 侧 4 处改动不变。

| 项 | v3 的问题 | v3.1 的做法 |
|---|---|---|
| dexmaker 版本形态 | 按「旧版字符串式 `Code`」隐含假设写生成器 | 2.28.5 的 `Code` 是 **Local 版**：`invokeDirect(method, result, thisLocal, args...)`，void 的 `result` 传 `null`，`this` 用 `code.getThis(genType)`。见第 4 章新增说明 |
| 依赖个数 | 只写「dexmaker（或等价实现）」 | **必须两个 jar**：`dexmaker` 的 POM 把 `dalvik-dx` 标成 `runtime` scope，只放前者的 67 KB 会在 `generate()` 时 `NoClassDefFoundError` |
| 包名 | 未写 | `com.android.dx`（`ProxyBuilder` 在 `com.android.dx.stock`），**没有** `com.linkedin.dexmaker` 这个包 |
| 离线接线方式 | 建议 `flatDir` + `implementation(name=...)` | `implementation(files("libs/xxx.jar"))`，仓库无关、不用改 `settings.gradle.kts` |
| `ProxyBuilder` | 未表态 | 明确**不进生产路径**（三条硬冲突，见 5.6） |
| R8 | 假设 debug 也开 minify | 实际 debug / release 都是 `isMinifyEnabled = false`；keep 清单先给结论，生效时机见 5.5 |

## 1. 现状：两处直接拒绝

| 位置 | 代码 | 行为 |
|---|---|---|
| [typecheck.rs:1712](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/typecheck.rs#L1712) | `check_anon_base()` | `java_class_exists(full) && !is_interface(full)` → 直接报错 |
| [interp.rs:4200-4205](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4200-L4205) | `Expr::NewAnon` 的 `is_class` 分支 | 运行期再报一次同样的错 |

接口路径已可用：[interp.rs:4127-4198](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4127-L4198) → [java.rs:2175 `make_proxy`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/java.rs#L2175) → 宿主 `Proxy.newProxyInstance`。`Proxy` 只能实现接口，所以 Java 类这条路只能在引擎外生成真实子类。

## 2. 总体方案

```
脚本: new Foo(arg){ m1(){...} m2(){...} }
  └─ Rust: SubclassSpec { parent, ctorDesc, methods[], superSlots[] }
       ├─ 分配全局 token；建 ScriptInstance（字段）+ 登记「空闭包集」
       ├─ 桥 makeSubclass(session, spec, token, ctorArgs) ──┐
       │                                                   ▼
       │                        宿主: spec hash → 缓存命中？否则生成 dex
       │                              InMemoryDexClassLoader(dex, hostLoader)
       │                              反射匹配构造器 → newInstance
       │                              写 __rbshToken + __rbshSession
       │                                                   │
       ├─ 回填 java_handle，注册闭包（this_obj = ScriptObj(inst)），入 token 表
       └─ 返回 Value::ScriptObj(inst)
       
父类回调 m1() → 生成类方法体（固定模板）→ ScriptDispatcher.invoke(token, session, sig, this, args)
     → NativeBsh.subclassCall(handle, token, sig, this, args)
     → Rust: 校验 token 归属 → 取闭包 → 跑脚本
```

关键取舍：

- **dex 由宿主生成**，Rust 侧不引入任何 dex 编码逻辑。
- **生成类不含业务逻辑**，方法体是固定模板；宿主生成器只需支持 `invoke-*`、`iget-wide`、`check-cast`、装箱/拆箱、`return`、`const`、`move`、`new-array` 这一小组指令。
- **类与会话解耦**：类名只由 spec 决定，全进程强缓存复用；会话身份放在实例字段里。ART 类不可卸载，因此明确放弃类卸载。
- **`this` 是 `ScriptObj`，不是 `Value::Obj`**：脚本字段、脚本方法、`super` 全部复用现有 `ScriptObj` 路径，只在「成员未命中」时回落到 Java handle。这是 v3 最重要的结构决定，避免在 4 处调用链上到处加 `Value::Obj` 分支。

## 3. Rust 侧改动（4 处 + 4 个桥 + 1 个反向 JNI）

### 3.1 `typecheck.rs` — 放开静态检查

`check_anon_base()` 改为：

- 父类是脚本类 / 脚本接口 / Java 接口 → 维持现状；
- 父类是 Java 类：`final` → 报错（新增桥 `isFinal`）；其余 → **通过**。

构造器实参匹配不要在这里重复实现——`infer_new` 已经会查，重复只会让同一个错误报两遍、且静态期与运行期在 varargs / null 字面量上容易不一致。查不到父类（`load()` 之后才认识）同样放行，交给运行期。

### 3.2 `interp.rs:4121 Expr::NewAnon` — 新增 Java 类分支

顺序（**必须按这个顺序**）：

1. **分配 token**：`java::new_subclass_token()`（**进程内** `AtomicLong`，跨会话唯一，永不复用）；
2. **建 `ScriptInstance`**（`class = "{full}$anon"`，`java_handle: None`），按 `def.fields` 填默认值；
3. **登记 token → 空闭包集**（`token → (closures: empty, inst)`）：父类构造器可能调用可重写方法，此时查不到闭包，走「默认值 + `onError` 一行」；
4. **求构造实参**（此时 `this` 仍是外层，符合 Java 语义）；
5. **调 `java::make_subclass`** 得到实例（`GlobalRef`），写回 `inst.java_handle`，同时把 `token` 的注册项补上实例；
6. **注册闭包**：`def.methods` 中非 static 方法各建一个 `Closure`，`this_obj: Some(Value::ScriptObj(inst.clone()))`、`this_class: Some(inst.class)`（照 [interp.rs:4188-4197](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4188-L4197) 接口代理分支的写法）；写回 token 注册项；
7. **回放初始化**：把 `Value::ScriptObj(inst)` 压 `this_stack`，按 `ClassDef.instance_init`（[ast.rs:293](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/ast.rs#L293)）顺序回放（字段初始化表达式与 `{ ... }` 块在解析期已按源码顺序交织）；失败则清 token 注册项并把错误抛出去；
8. 返回 `Value::ScriptObj(inst)`。

注意点：

- **闭包注册必须在 `makeSubclass` 之后**：`this_obj` 要拿真实的 `inst`（含 `java_handle`），提前注册只会得到一个没有 handle 的壳；
- 第 3 步的空闭包集是构造期回调的唯一兜底，**不能 panic、不能抛 `AbstractMethodError`**；
- 脚本没实现的父类 abstract 方法由宿主生成「一律返回默认值」的方法体，同样走 dispatcher；
- 静态方法、`super` 不在本步处理（见 3.3）。

### 3.3 第 4 处改动：`ScriptInstance.java_handle` + 未命中回落

`this` 用 `ScriptObj` 承载后，需要一个「脚本字段优先、Java 成员兜底」的规则：

```rust
pub struct ScriptInstance {
    pub class: String,
    pub fields: HashMap<String, Value>,
    /// 宿主生成的子类实例；只有匿名继承 Java 类的实例才有。
    pub java_handle: Option<GlobalRef>,
}
```

需要补的回落点（**这四处一起改，少一处 P1 就卡住**）：

| 位置 | 现状 | 改动 |
|---|---|---|
| [interp.rs:4653-4672 `eval_member`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4653-L4672) | `fields` → `get_static` → 报错 | 中间插入：有 `java_handle` 时 `java::get_field(handle, name)` |
| `eval_call` 的 `ScriptObj` 分支（脚本方法查找处） | 找不到方法即报错 | 插入：有 `java_handle` 时走现有 `java::invoke` |
| [interp.rs:5881 / 6193 赋值](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L5881) 的 `ScriptObj` 分支 | 只写 `fields` | 字段不存在且有 `java_handle` 时 `java::set_field` |
| 脚本对象转 Java 句柄的路径（`register_script_obj` / `to_java`） | 走注册表 id | 有 `java_handle` 时**优先**直接返回它 |

`this` 的取用本身**不需要改**：[interp.rs:4332 `Expr::This`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4332) 读 `this_stack` 栈顶，`call_closure` 用 `this_obj` 重建栈（[interp.rs:2789](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L2789)），所以只要 `this_obj = Some(ScriptObj(inst))`，`this.getWidth()` 就能命中上面的未命中回落。

### 3.4 `super`

[interp.rs:4954 `call_super_method`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L4954) 现在从 `ScriptObj.class` 查脚本父类；Java 父类查不到时：

- 顶部是 `ScriptObj` 且 `java_handle.is_some()` → 走桥 `superCall(session, handle, name, erasedDesc, args)`；
- 不需要新增 `Value::Obj` 分支（v2 的写法作废）。

`super.field = v`（[interp.rs:5840](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/interp.rs#L5840)）同样在 `ScriptObj` 分支里：脚本类找不到字段且有 `java_handle` 时直接 [`java::set_field`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/java.rs#L1925)（宿主 `JavaBridge.setField` 已存在，[JavaBridge.kt:511](file:///c:/Users/ASUS/AndroidStudioProjects/rust/app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt#L511)），**不需要新桥**。

### 3.5 `java.rs` — 新增桥调用

按 [`make_proxy`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/native/rbsh/src/java.rs#L2175) 的写法，各加一个 `pub fn` + `_inner`：

```rust
// session, 父类名, 构造签名, 方法表(name|desc), super 表(name|desc), token, 构造实参
const SIG_MAKE_SUBCLASS: &str = "(JLjava/lang/String;Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;J[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_SUPER_CALL: &str   = "(JLjava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_RELEASE_SUB: &str  = "(J)V";
const SIG_IS_FINAL: &str     = "(Ljava/lang/String;)Z";
```

token 分配放在新的 `pub fn new_subclass_token()`：进程级 `AtomicLong`，起点 1，0 保留为「已 detach」。注册表复用 `java.rs` 既有的 `SessionRegistry` 思路，但键是 **token**，值是 `(session, closures, inst)`，会话销毁时按 session 批量清。

### 3.6 `lib.rs` — 反向 JNI 入口

```rust
// handle（会话所有权）, token, 方法签名, this, 参数
// (JJLjava/lang/String;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;
nativeSubclassCall(handle, token, sig, thisObj, args)
```

- 先校验 `token` 注册项里的 session 与 `handle` 一致（防 handle 复用/串会话），不一致返回 `stale`；
- 不要复用 `nativeScriptCall`：后者的 id 语义是「脚本类实例」，混用会污染 `java.rs` 的 `objects` 注册表；
- 进入解释器前后按现有 N1 的句柄所有权 / 闸门规则处理。

### 3.7 桥方法总表

| 方法 | 签名 | 用途 |
|---|---|---|
| `makeSubclass` | `(JLjava/lang/String;Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;J[Ljava/lang/Object;)Ljava/lang/Object;` | 生成/复用类并实例化 |
| `superCall` | `(JLjava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/Object;` | `super.m()` |
| `releaseSubclasses` | `(J)V` | 会话销毁：detach 全部实例 |
| `isFinal` | `(Ljava/lang/String;)Z` | 静态期 `final` 检查 |
| `nativeSubclassCall`（JNI，反向） | `(JJLjava/lang/String;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;` | dex → 脚本闭包 |

## 4. SubclassSpec 与生成类规范（宿主执行）

| 项 | 约定 |
|---|---|
| 类名 | `rbsh.gen.S<sha1(parent|ctorDescs|methods|superSlots)[0..12]>`，**不含 session** |
| 父类 | 脚本里的 `base` 全名（`resolve_class_name` 后的结果） |
| 访问标志 | `ACC_PUBLIC`，不加 `ACC_FINAL` |
| 实例字段 | `public long __rbshToken` + `public long __rbshSession`（两个都要，见 5.2） |
| 构造器 | 为父类**每个可见**（public / protected）构造器生成同签名转发；跨包 package-private 与 private 不可见；varargs 按擦除后的数组签名；方法体 = `invoke-direct {p0,...} Parent-><init>(...)V` + 写两个字段 |
| 重写方法 | 父类所有 abstract 方法 ∪ 脚本声明的方法，按**擦除签名**各生成一份；**不生成 bridge 方法**；跳过 final 方法 |
| 方法体 | 读两个字段 → 参数装箱成 `Object[]` → `invokestatic ScriptDispatcher.invoke(JJLjava/lang/String;Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;` → `check-cast` + 拆箱 → `return`；`void` 直接 `return-void`。**`p0` 就是 this**，不要再塞进 `args[0]` |
| 装箱覆盖 | `Z B C S I J F D` 八种全部覆盖 |
| super 槽 | 每个 `(name|desc)` 生成 `public Object __rbshSuper$<i>(Object[] args)`，方法体是真正的 `invoke-super`（含装箱/拆箱） |
| detach | `public void __rbshDetach() { this.__rbshToken = 0; this.__rbshSession = 0; }` |
| dex 版本 | 035（minSdk 28 全兼容） |
| 规模 | 一个 dex 只装一个生成类，不做多 dex 拆分 |

**dexmaker 2.28.5 的 `Code` 是「Local 版」（`javap` 核实，P0-0 编译期已踩到）**

```
public <D,R> void invokeDirect(MethodId<D,R> method, Local<? super R> result,
                              Local<? extends D> instance, Local<?>... args)
public <T> Local<T> newLocal(TypeId<T>)
public <T> Local<T> getThis(TypeId<T>)
public <T> void loadConstant(Local<T>, T)
public void returnVoid() / returnValue(Local<?>)
public <D,V> void iput(FieldId<D,V>, Local<? extends D>, Local<? extends V>)
```

- 没有 `invokeDirect(methodId, "this")` 这种字符串重载（那是 1.x 的写法）。`this` 必须 `code.getThis(genType)` 取 `Local`；返回 `void` 时 `result` 传 `null`；
- 构造器转发的实际展开：`getThis(genType)` → `loadConstant(longToken)` … → `iput(genType.getField(TypeId.LONG, "__rbshToken"), thisLocal, tokenLocal)` → `returnVoid()`；
- 没有装箱/拆箱的语法糖，"八种装箱" 每个都要自己 `newLocal` + `invokeStatic Integer.valueOf(I)Ljava/lang/Integer;`（`aget`/`aput` 进 `Object[]`）；super 槽同理，只是把 `invokeDirect` 换成 `invokeSuper`；
- 生成入口用 `DexMaker.generate(): byte[]`（无参），不要 `generateAndLoad`（会写临时文件到 `code_cache`）；
- 声明入口：`DexMaker.declare(TypeId, String sourceFile, int flags, TypeId supertype, TypeId... interfaces)`、`Code declare(MethodId, int)`、`void declare(FieldId, int, Object)`。
- **`declare` 的 `MethodId` 必须挂在生成类上，只有 `invokeSuper` / `invokeDirect` 才用父类的 `MethodId`**（真机 P0-0 第一版就死在这条）：

  ```kotlin
  // 对：在 gen 上重写 getOutline
  dm.declare(gen.getMethod(TypeId.VOID, "getOutline", viewId, outlineId), Modifier.PUBLIC)
  // 错：用父类 MethodId 声明
  dm.declare(parent.getMethod(TypeId.VOID, "getOutline", viewId, outlineId), Modifier.PUBLIC)
  ```

  第二种写法的报错是 `IllegalStateException: Undeclared type Landroid/view/ViewOutlineProvider; declares members: [] ...`——`declare` 是把方法挂到 `MethodId` 的 declaring type 上，而父类的 `TypeDeclaration` 不在本 `DexMaker` 实例里。生成器里「重写方法」和「super 槽」两块要严格区分这一点。

**生成器必须有对拍测试**：`javac -source 8 -target 8` + `d8` + `baksmali`，与生成结果逐指令比对。这是真机校验期之前唯一能发现 dex 结构错误的手段。

## 5. 宿主侧实现

### 5.1 `JavaBridge.makeSubclass`

```kotlin
@JvmStatic
fun makeSubclass(session: Long, parent: String, ctorDesc: String,
                 methods: Array<String>, superSlots: Array<String>,
                 token: Long, args: Array<Any?>): Any
```

1. `key = sha1(...)` → `SubclassCache`（**强引用** `Class<*>`，全进程常驻）；
2. 未命中：生成 dex → 建 loader → `Class.forName(name, true, loader)` → 入缓存；
3. **loader 的 parent**：默认宿主 App loader（boot 类在其父链上可见，`ScriptDispatcher` 也能看见）。仅当父类来自别的插件 loader 且 App loader 看不见它时改成嵌套；**永不传 null**；
4. 反射取 `getDeclaredConstructor(擦除参数类型…)` → `isAccessible = true` → `newInstance(*args)`；
5. 写 `__rbshToken` / `__rbshSession`（public，直接 `setLong`）；
6. 登记 `session → 实例弱引用列表`；返回实例。

### 5.2 `ScriptDispatcher.invoke`

```java
public static Object invoke(long token, long session, String sig, Object self, Object[] args)
```

- `token == 0` → 返回默认值，**绝不进 native**；
- 其他 → `NativeBsh.subclassCall(session, token, sig, self, args)`；返回 `stale` 同样转默认值；
- token 与 session 一起传，是为了让 native 侧做一致性校验——只靠会话内 token 在旧实例 detach 竞态下会串到新会话（复用 = UAF）；
- **线程策略抄 [JavaBridge.lambdaInvoke](file:///c:/Users/ASUS/AndroidStudioProjects/rust/app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt#L448)**：`void` + 主线程 → `tryEnterGate`，失败走 [`scheduleLambda`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt#L477) 延迟重试并立即返回；其他情况同步 `lambdaCall`。不要自造超时；
- 异常统一 catch：`stale` → 默认值；其他 → 复用 [`reportCallbackError`](file:///c:/Users/ASUS/AndroidStudioProjects/rust/app/src/main/java/me/lengyu/rbsh/engine/JavaBridge.kt#L437) 打日志后返回默认值，**同时** Rust 侧 `onError` 一行脚本栈。

### 5.3 `superCall`

`makeSubclass` 时按 `superSlots` 建 `Map<"name|desc", Method>`（指向 `__rbshSuper$i`），`superCall` 直接 `method.invoke(thisObj, args)`。dex 内部 `invoke-super` 由 ART 链接，不经过反射，不受 hiddenapi 影响。

### 5.4 生命周期

1. **detach**：`releaseSubclasses(session)` 在闸门内对每个实例反射调 `__rbshDetach()`，再清 token 表；必须持闸门，避免与在途 `subclassCall` 交叉；
2. **撤销宿主引用**：`setOutlineProvider` / `setBackground` / `registerReceiver` / `Timer` / `setAdapter` 的逆操作沿用现有登记表；
3. **类缓存不清**：按 spec 强缓存常驻；实例只存弱引用，实例没了就不需要 detach。

### 5.5 混淆

生成类运行时产生，不需要 keep。需要 keep 的是被 dex 硬编码引用的成员，以及 dexmaker 自身。

**现状（实测）**：`app/build.gradle.kts` 的 `debug` 与 `release` **都是 `isMinifyEnabled = false`**，所以下面这组规则现在不生效也不报错；等真开 minify 时一次性加上并验证，不要提前留下「写了但没跑过」的配置。

```proguard
# 生成类里硬编码的静态入口
-keep class me.lengyu.rbsh.engine.ScriptDispatcher { public static *** invoke(...); }
-keep class me.lengyu.rbsh.engine.JavaBridge { public static *** setField(...); public static *** getField(...); }

# dexmaker：只 keep 顶层 API 不够
-keep class com.android.dx.** { *; }
```

为什么整包 keep：生成器只用到 `DexMaker` / `Code` / `TypeId` / `MethodId` / `FieldId` / `Local` / `Label` 这一小撮 API，但 `generate()` 会深入 `com.android.dx.dex.*`（147 类）与 `rop.*`（85 类），其中大量类型按名字做解析；先收缩再调试 `NoClassDefFoundError` 的时间成本远高于多留 232 个类。真要裁剪，等 P0 落地后按实际调用路径逐类验证。

### 5.6 构建与依赖（离线环境）

**已落地（P0-0 完成的部分）**

QEdge 离线，Gradle 缓存里既没有 dexmaker 也没有 `androidx.recyclerview`。两个 jar 已手工下载并放到 `app/libs/`：

| 文件 | 大小 | 坐标 | 内容 |
|---|---|---|---|
| `dexmaker-2.28.5.jar` | 67,804 B | `com.linkedin.dexmaker:dexmaker:2.28.5` | `com.android.dx.DexMaker/Code/TypeId/MethodId/FieldId/Label` + `com.android.dx.stock.ProxyBuilder`；47 个条目，**不含** `com/android/dx/dex/*` |
| `dalvik-dx-9.0.0_r3.jar` | 1,029,401 B | `com.jakewharton.android.repackaged:dalvik-dx:9.0.0_r3` | 真正的 dex 序列化实现：`com.android.dx.dex.*` 147 类 + `rop.*` 85 类 |

两点容易踩空：

- **坐标不是 `com.linkedin.dexmaker:dalvik-dx`**（404）。它只在 dexmaker 的 POM 里以 `runtime` scope 出现，group 是 `com.jakewharton.android.repackaged`；
- **两个 jar 必须同时存在**。只放 67 KB 那个能编译通过（API 签名里不出现 dx 类型），但 `generate()` 运行期会 `NoClassDefFoundError: com.android.dx.dex.file.DexFile`。

依赖写法（`app/build.gradle.kts`）：

```kotlin
implementation(files("libs/dexmaker-2.28.5.jar"))
implementation(files("libs/dalvik-dx-9.0.0_r3.jar"))
```

不需要 `flatDir`，也不用改 `settings.gradle.kts`——`files(...)` 直接持文件路径，与仓库无关，`--offline` 不会拦。`flatDir` 只在写 `implementation(name = "dexmaker", ext = "jar")` 这种坐标形式时才需要。

**包名（实测）**：入口在 `com.android.dx`，**不存在** `com.linkedin.dexmaker` 包；`ProxyBuilder` 在 `com.android.dx.stock`。

**为什么不走 `ProxyBuilder`**

它自带「生成子类 + 构造器转发 + 装箱/拆箱」，能省一半生成器代码，但与 v3 的三条硬约束冲突：

1. 不支持给生成类加字段 → `__rbshToken` / `__rbshSession` 无处放，只能退回 `WeakHashMap` side table（v3 已删的设计，还会把 detach 竞态带回来）；
2. 未 `implementing()` 的方法方法体是 `invoke-super` → 遇到抽象方法直接 `AbstractMethodError`；v3 要求「脚本没实现 → 返回默认值 + `onError`」；
3. 不能作为脚本 `super.m()` 的入口（`superCall` 要按签名精确调用父实现），也无法承载 `instance_init` 回放。

结论：生产路径用 `DexMaker` 手写，跟 P0 代码同一条路径；`ProxyBuilder` 只在 P0-0 作备选链路验证，本次未使用。

**P0-0 实测记录**

- `:app:assembleDebug --offline` 通过。自检放在 **debug 源集**（`DexProbe` + debug manifest 的 receiver，`am broadcast -a me.lengyu.rbsh.PROBE` 触发），因为 main 源集的 `MainActivity` 没有自检挂接点、也没有 PROBE 机制；
- 打包实证：两 jar 的类落在 `classes8.dex`（含 `DexMaker` / `ProxyBuilder` / `dalvik/dx`），`DexProbe` 与生成类名 `rbsh/probe/GenOutline` 在 `classes3.dex` —— 依赖确实进了 APK，不是只挂在编译 classpath；
- **体积成本比预估大**：整套 `dalvik-dx` dex 化后 `classes8.dex` 约 10.6 MB，不是两个 jar 的 1.1 MB；debug APK 43.8 MB。开 minify 前全量 dx 都会随包发布，这是这个方案的固定成本（替代方案是自己写 dex writer，或换更小的生成库）；
- 生成入口用 `generate(): byte[]` + `InMemoryDexClassLoader(ByteBuffer.wrap(dex), appLoader)`，不走 `generateAndLoad`（临时文件 + `code_cache` 写入/清理）；
- **真机验证已通过**（`10CCAM1MF6000K8`，Android 13）：`RESULT PASS`，实际输出
  `dex=608B` / `loader=dalvik.system.InMemoryDexClassLoader` / `class=rbsh.probe.GenOutline` /
  `super=android.view.ViewOutlineProvider` / `assignable=true` / `instance=rbsh.probe.GenOutline`。
  即「`DexMaker` 生成 → `generate()` 拿 `byte[]` → `InMemoryDexClassLoader(parent = App loader)` → 加载 → 继承 framework 类 → 实例化 → 调用重写方法」全链路成立；
- 第一版真机失败的教训已回写第 4 章：`declare` 用了父类 `MethodId` → `IllegalStateException: Undeclared type ...`；改成生成类 `MethodId` 后通过。

**其余离线约束（原样保留）**

- **验收用例 6** 改用 framework 自带的抽象泛型父类 `android.widget.BaseAdapter` 替代 `RecyclerView.Adapter`，避免引入 `androidx`；`RecyclerView` 只在有缓存时作为补充用例；
- 现有专用适配器保留（`setOutlineProvider` / `createDrawable` / `scheduleTimer` / `registerReceiver` / `createRecyclerAdapter` / `createRecyclerDecoration`），新语法上线后作为无需生成 dex 的快速路径；
- 若将来拿不到 dexmaker：要么宿主内置极简 DexWriter，要么整个特性暂停——**不要假装用 `dx`/`d8` 在设备上跑**（Android 上没有可用 CLI）。

## 6. 验收用例

| # | 用例 | 覆盖点 |
|---|---|---|
| 1 | `new ViewOutlineProvider(){ getOutline(View,Outline) }` | 抽象类 + void 多参 + `this` |
| 2 | `new TimerTask(){ run() }` | 无参 void + 父类构造期回调（空闭包兜底） |
| 3 | `new BroadcastReceiver(){ onReceive(Context,Intent) }` | 抽象方法 + 宿主注册/注销 |
| 4 | `new Drawable(){ draw/setAlpha/getOpacity }` | 返回值 + 八种装箱 |
| 5 | 父类方法里 `super.m()`、`super.f = 1` | super 桥 + 字段写入 |
| 6 | `new BaseAdapter(){ getCount/getView/... }` | 泛型/多方法父类的擦除签名重写（不依赖 androidx） |
| 7 | 插件停止 → `releaseSubclasses` | 无脚本回调、无 UAF、无残留 Timer/Receiver |

## 7. 分期

| 阶段 | 内容 | 可验证结果 |
|---|---|---|
| **P0-0** | 5.6 依赖验证：两个 jar 编译 + 真机加载空生成类（`DexProbe`） | **已完成**：编译/打包通过，真机 `RESULT PASS`（`dex=608B`，`assignable=true`，App loader 生效） |
| **P0** | 3.1 + 3.2（不含 super、不含初始化回放）+ 3.3（`java_handle` + `eval_member` 回落）+ 3.5 / 3.6 + 4 + 5.1 / 5.2。生成器只支持「单个 `void` 抽象方法 + 无参构造器转发」 | 用例 1、2、3 |
| **P1** | 返回值 + 全部装箱 + 3.2 第 7 步（字段初始化 + `instance_init` 回放）+ 其余回落点（调用 / 赋值 / 转 Java） | 用例 4 |
| **P2** | 3.4（`superCall` + `super.field`）+ 5.3 | 用例 5、6 |
| **P3** | 5.4 生命周期收尾 + 5.5 混淆 + 反复启停压测 | 用例 7 |

## 8. 已知边界（写进 README 告知插件作者）

- 脚本对象没有真实 `Class`：`this.getClass()` 返回 `rbsh.gen.S...`，`this instanceof 脚本类` 不成立，静态类型仍是父类；
- **生成类永不卸载**：数量 = 用到的不同父类数（不是会话数），每类一个 `InMemoryDexClassLoader`；
- 脚本字段存在 Rust `ScriptInstance.fields`，不出现在 `getDeclaredFields()`；`this.f` 优先脚本字段，同名时**不会**读到父类同名字段；
- 父类构造器里调用的可重写方法拿不到脚本实现（返回默认值，`onError` 记一行）；
- 非 Xposed 环境重写非 SDK 方法可能被 hiddenapi 拦截（QEdge 在 Xposed 内通常已豁免）；
- 匿名类里引用外层局部变量靠闭包捕获，不生成字段；跨回调保留状态请显式声明脚本字段；
- `private` / 跨包 `package-private` 构造器不可见；`protected` 方法重写成 `public` 合法，但会出现在 `getDeclaredMethods()` 里。

## 9. P1 实施决定（2026-11-13）

P1 = **返回值 + 全部装箱 + 带参构造器**。改动全在 Kotlin 侧（`SubclassGen` / `JavaBridge` /
`ScriptDispatcher`），**不改 JNI 签名、不重新编 .so**。

### 9.1 返回值

`emitOverride` 三处改动：

1. `gen.getMethod(TypeId.VOID, name, ...)` → `gen.getMethod(typeId(method.returnType), name, ...)`；
2. `invokeStatic` 的 result 从「丢弃用的 Object 局部」改为真正的返回值局部；
3. 出口分支：
   - `void` → `returnVoid()`（现状）；
   - 引用类型 → `code.cast(local, typeId(ret))` 后 `returnValue`；
   - 基本类型 → 先把 `Object` 交给 `ScriptDispatcher.toXxx(Object)`，再 `returnValue`。

基本类型走宿主静态助手而不是 dex 内联拆箱，原因：脚本返回 `null` 时必须给默认值，而
DexMaker 的 `Code` 没有可用的 null 常量与 `if-null` 分支；放 Java 里一行 `?: false` 就够，
也不用为八种类型各写一遍 `compare`/`Label`。助手表（`@JvmStatic`，全部 null 安全）：

```kotlin
fun toBoolean(v: Any?): Boolean = v as? Boolean ?: false
fun toInt(v: Any?): Int = (v as? Number)?.toInt() ?: 0
// toByte / toShort / toChar / toLong / toFloat / toDouble 同构
```

引用类型返回脚本对象时，`cast` 的目标是父类方法声明的类型，脚本返回实现类的实例即可通过；
返回不兼容类型会抛 `ClassCastException`，由父类调用方看到，和 Java 里类型写错的表现一致。

### 9.2 带参构造器

1. **Rust 侧不改**：`interp.rs:2873` 已把 `vals` 作为 `args` 传给桥，`ctor_desc` 保持 `""`；
2. 生成器为父类**全部可见**（public / protected）构造器发同签名转发，方法体重命名为
   `self` + 逐个 `getParameter` → `invoke-direct`；token 字段清零照旧。缓存键从
   `parent#方法签名集` 扩成 `parent#方法签名集#构造器签名集`，否则「同一父类、父类构造器
   集合变过（跨版本）」会命中过期的生成类；
3. `SubclassGen.resolve` 不需要实参，转发集合由父类决定；
4. `JavaBridge.makeSubclass` 删掉「非空即抛 `UnsupportedOperationException`」的守卫，改为：
   `ctorDesc` 非空时按 JNI 描述符在生成类上精确取；为空则复用 `findCtor` 按实参打分
   （先装箱类型严格匹配，再允许加宽/可变参数）。`superSlots` 非空仍抛 P2 提示。

### 9.3 super 槽：仍按文档放 P2，不进 P1

原因不是工作量，而是**语义不可简化**：P1 若只给「被重写的方法」各发一个槽，脚本调
`super.toString()`（未重写方法，最常见的 super 用法）就找不到槽，等于做了个错的一半。
正确做法是 3.4 的完整链路：Rust 从 AST 收集 `super.x()` 的 `(name|desc)` 集 → 填入
`make_subclass` 的 `supers` 数组 → 生成器按该表发 `__rbshSuper$i` → `superCall` +
`call_super_method` 回落。这条链路要动 `interp.rs` 与生成器缓存键，和「返回值」混在一个包里
真机排查会互相干扰，所以单独发 P2 包。

### 9.4 验收

- 用例 4（`Drawable`：`draw` / `setAlpha` / `getOpacity`）验证返回值 + 装箱；
- 新增用例 8：`new java.io.ByteArrayOutputStream(64){ close() }` —— 父类有 0 参与 int 两个
  构造器，能同时验证「带参构造器选中」与「返回值（`size()` 是父类方法，不走重写）」；
- 回归用例 1、2、3 必须仍然 PASS（P0 已过，防生成器改坏）。

### 9.5 真机结果（2026-11-29，vivo V2166BA / Android 13 / arm64）

`app/src/debug` 的 `SubclassProbe` 触发式自检 12/12 PASS：case1/2/3（回归）、case4（返回值 +
装箱 + 多方法）、case8（带参构造器）、bug1-getinterface（代理回调，且回调里 `this.hits` 可读）、
三条 lambda 语义用例（见 10.5）、bridge-A/B/C（Bug 3、host loader 的 `Class.forName`、
继承插件 dex 里的类）。

真机暴露并修掉一个 P1 缺陷：`collectOverrides` 原先按整条继承链收集 abstract 方法，
把「祖先抽象、后代已实现」的 `OutputStream.write(int)` 也算进来，生成类多覆盖一个 `write`，
`out.write(65)` 于是走进 `ScriptDispatcher` 并报
`the anonymous class instance is no longer attached`。改为按**最派生那份声明**判断是否仍
abstract 后，case8 由 FAIL 转 PASS。


## 10. 宿主 ClassLoader 通道（2026-11-29）

来源：QEdge 提交的 `QEdge_bug报告.md`。Bug 1/3 的修复和 Bug 2 的引擎半边，都落在这一章。

### 10.1 为什么必须有一条通道

引擎的类解析此前只有一条路：`JavaBridge.resolveClass` → `Class.forName`，用的是**引擎自身
loader**。它看得见 framework 类和模块类，看不见宿主 App 的类（`com.tencent.*`），也看不见
宿主 `loadDex` 进来的类。后果三处同源：

| 现象 | 链路 |
|---|---|
| `getInterface(java.lang.Runnable.class)` 建得出代理，回调却报 `<script> has no method run` | 与 loader 无关，见 10.2 |
| `getInterface(someClass)` 报「找不到类」 | `class_name_of` 把 `Class` 降级成 `getName()` 字符串，再按名字重解析 |
| `loadDex` 之后脚本里 `Class.forName("qedge.bridge.Bridge")` 失败 | 同上，解析只走引擎 loader |
| P1 无法 `new com.tencent.xxx.Yyy(){...}` | `SubclassGen` 的 parent 是引擎 loader，父类不可见 |

### 10.2 Bug 1：`<script>` 的成员调用要回落到顶层函数表

`this.getInterface(...)` 的代理回调走 `NativeBsh.scriptCall` → `call_script_obj_by_id` →
`invoke_value_method`。`<script>` 这个伪类只存在于 `self.script_this`，**不在 `self.classes`**，
所以 `find_method_owner` 永远返回 `None`，最后报 `"<script> has no method run"`；
而 `this.run()` 走 `eval_call` 的 `Expr::Member(This)` 特判 → `call_by_name` → 第 4 步查
`self.funcs`，所以能调。

修法：`invoke_value_method` 的 `SCRIPT_THIS` 分支在 builtin、`getClass` 之后补一条
`funcs` / `host_funcs` 回落，调 `call_function`。

### 10.3 Bug 3：`getInterface` 收到 `Class` 时不许降级成类名

新增桥方法 `JavaBridge.scriptProxyForClass(long session, long id, Class type)`，JNI 签名
`(JJLjava/lang/Class;)Ljava/lang/Object;`，内部与 `scriptProxy` 共用实现，只是直接用
`type.classLoader` 建 `Proxy`。

Rust 侧 `script_this_get_interface` 先用 `java::is_instance(env, v, "java.lang.Class")` 判别：
是 `Class` 对象就 `java::script_proxy_for_class`，否则才走 `class_name_of` 按名解析。
**新增方法必须用新名字**：`java.rs` 的 `bridge()` 按方法名缓存 `MethodID`，同名重载会拿错 ID。

### 10.4 通道：`JavaBridge.installHostClassLoader(loader)`

- `@JvmStatic`，宿主在 `eval` 之前调一次；传 `null` 恢复默认行为，调用会清空 `classCache` / `methodCache`。
- `loadClassOrNull` 的次序是「引擎 loader → 宿主 loader」，保证引擎自身类永远优先。
- `SubclassGen` 用 `ChainLoader(host, engine)` 作为 `InMemoryDexClassLoader` 的 parent：
  生成类既要解析 `ScriptDispatcher`（引擎 loader），也要解析父类（可能只在宿主链上）。
- 不加 `BshHost` 接口方法：QEdge 的 host 是 Java 匿名类，Kotlin 接口加带默认体的方法在
  未开 `-Xjvm-default=all` 时会变成抽象方法，直接把宿主编译打炸。

### 10.5 lambda 成员调用：对齐官方 bsh 的 `bsh.BshLambda`

原实现里 `invoke_value_method` 的 `Value::Lambda` 分支直接 `call_value`，把成员调用当成
「调用这个 lambda」，于是 `r.getClass()` 真去跑了一遍闭包体、把闭包体的返回值（通常 null）
当方法返回值 —— 报告里「`getClass()` 返回 null，`getName()` NPE」就是这么来的。

语义按 bsh 3 的 `BshLambda` 定（源码 `bsh/BshLambda.java`）：

| bsh | rbsh |
|---|---|
| lambda 求值为 `bsh.BshLambda` 对象，`implements Serializable`，不实现任何函数式接口 | `Value::Lambda`（Java 侧标记类 `LambdaHandle`） |
| `toString()` → `<lambda: (p1,p2)>` | 同格式，`display()`/字符串拼接也改用它 |
| `getClass()` → `BshLambda.class`（继承自 Object） | `LambdaHandle.class` |
| `castLambda`：`toType == Object` 保持原值，否则 `convertTo(target)` 得真实实现 | 声明/赋值类型是接口 → `make_proxy` 转代理；`(Iface) lambda` 强转同样转代理；`Object`/`var` → 保持原值；不匹配抛 `ClassCastException` |
| `Types.isAssignable(dummyType, fi)` 决定 `instanceof` | **宽松版**：按函数式接口唯一抽象方法的参数个数判定（`JavaBridge.functionalArity`），不比参数类型 |
| 每个 lambda 生成唯一 dummy 接口类型（ASM），供重载解析区分 | 无。重载解析里 lambda 仍是固定分（非 Object 一律 2 分），见 §10.6 |
| 其它方法不存在 → 报错 | `lambda has no method X`，绝不执行闭包体 |

实现落点：`interp.rs` 的 `lambda_member` / `method_ref_member`、`coerce_decl_java`
（声明期收口，`insert_decl` + `assign_in_scope` 两处接入）。
直接调用 `f()`（`var f = () -> {...}; f();`）保持可用，属 rbsh 便利语法，未改。

### 10.6 与 bsh 二改版（Desktop/bsh）的差距：已补齐

`BshLambda` 那版用 ASM 给每个 lambda 生成唯一 dummy 接口类型，`convertTo` 再用
`WrapperGenerator` 生成适配类，好处是重载解析能按「参数个数 + 参数类型」精确挑。
我们现在用更轻的办法拿到同等效果：

| bsh 二改版 | rbsh |
|---|---|
| `BSHLambdaExpression.paramsTypes` 保留形参类型 | `ast::Expr::Lambda.params: Vec<Param>`，parser 不再丢 `scan_type_from` 的结果；`bind_params` 按类型 `insert_typed`（强类型绑定） |
| dummy 类型 + `isAssignable(Method, round)` 参与重载 | `score_param` 里对 lambda 调 `JavaBridge.functionalArity`：目标不是函数式接口或 arity 不符 → `None`（直接淘汰），命中给 6 分 |
| `methodFromFI` + WrapperGenerator 生成实现类 | `java::make_proxy`（`java.lang.reflect.Proxy`） |
| `castLambda` 校验 + `convertTo` | `cast_value` 同样按 arity 校验后 `proxy_for` |
| `invokeInt/invokeBoolean/...` 返回类型适配 | `JavaBridge.coerce(scriptCall(...), method.returnType)` |

剩余差异只有：lambda 的**形参类型**会参与绑定和数值收口，但不参与「目标参数类型」的
匹配（bsh 会比 `isSignatureAssignable`），所以 `(Integer a) -> ...` 传给 `IntUnaryOperator`
这种「装箱不一致」的情况我们放行、bsh 会拒。实践中没影响。

### 10.7 命名类继承 Java 类

原先 `rewrite_supertypes` 直接拒绝「脚本类 extends Java 类」，理由是 new 出来的是
ScriptInstance、不是 JVM 实例。现在命名的脚本类也走 10.1–10.4 的子类桥：

- `create_instance`：脚本类的父类解析成 Java 类 → 调 `new_java_subclass`，
  `script_class` 传类名本身（匿名传 `父类$anon`），实例的 `java_handle` 是生成类实例；
- 声明期只拒绝「该脚本类自己也声明了构造器」——脚本构造器与宿主构造器的串联还没做，
  与其静默生成没跑构造器的对象，不如报错并提示用匿名写法；
- 字段仍存 `ScriptInstance.fields`（与匿名一致），不落 Java 字段。

真机 `bridge-D-named-class` 验证：`class MyCb extends qedge.bridge.Base { void tick(){...} }`
→ `new MyCb().tick()` 进脚本、`name()` 走真实父类。

这样一来 `createSubclass(parent, handler)`（DexMaker 的 `ProxyBuilder` 那套）就没有必要了：
同一能力用 `new X(){...}` / `class X extends ...` 就能表达，不必再维护第二套 dex 生成器。

