package com.foo;

/**
 * 仅用于验证「通配符导入遮蔽内建快路径」的测试类，只在 debug 变体里编译。
 *
 * <p>脚本里写 {@code import com.foo.*;} 后调用 {@code Math.sqrt(16.0)}，
 * 应当解析到本类（返回 999.0）而不是 {@code java.lang.Math} 的内建快路径（4.0）。
 */
public final class Math {
    private Math() {
    }

    public static double sqrt(double v) {
        return 999.0;
    }

    public static int max(int a, int b) {
        return -1;
    }
}