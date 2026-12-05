// 循环、增强 for、异常与方法定义
int[] nums = { 3, 1, 4, 1, 5, 9, 2, 6 };
int sum = 0;
for (int n : nums) {
    sum += n;
}
print("sum = " + sum);

try {
    int x = 1 / 0;
} catch (Exception e) {
    print("caught: " + e);
}

int fib(int n) {
    if (n < 2) return n;
    return fib(n - 1) + fib(n - 2);
}
print("fib(10) = " + fib(10));
