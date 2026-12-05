// 调用 Java / Android 标准库
String text = "rust bsh";
print("upper: " + text.toUpperCase());

StringBuilder sb = new StringBuilder();
for (int i = 0; i < 3; i++) {
    sb.append("item").append(i).append(' ');
}
print(sb.toString());

print("now: " + new java.util.Date());
