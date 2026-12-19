package me.lengyu.rbsh;

/**
 * P1-3 探针：包私有抽象方法在别的包里无法实现。
 *
 * 生成类位于 `rbsh.gen` 包，不属于本包，因此 `hidden()` 对它不可见；
 * `SubclassGen.collectOverrides` 必须在生成期就报错，而不是等到调用时
 * 抛 `AbstractMethodError`。Kotlin 没有包级私有，所以用 Java 写。
 */
public abstract class ProbePkgAbstract {
    abstract void hidden();
}
