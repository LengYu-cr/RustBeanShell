package com.foo;

/** 仅 debug 变体：验证 char 代理项在跨桥路径上不被改写。 */
public final class CharProbe {
    private CharProbe() {
    }

    public static char[] surrogates() {
        return new char[]{'\uD800', '\uDC00', 'A'};
    }

    public static int sum(char[] a) {
        int t = 0;
        for (char c : a) {
            t += c;
        }
        return t;
    }

    public static int code(char c) {
        return c;
    }

    public static int strlen(String s) {
        return s.length();
    }
}