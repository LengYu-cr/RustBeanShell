package me.lengyu.rbsh.ui

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.OffsetMapping
import androidx.compose.ui.text.input.TransformedText
import androidx.compose.ui.text.input.VisualTransformation

/** Java / BeanShell 关键字，用于语法高亮。 */
private val KEYWORDS = setOf(
    "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "const",
    "continue", "default", "do", "double", "else", "enum", "extends", "final", "finally", "float",
    "for", "goto", "if", "implements", "import", "instanceof", "int", "interface", "long", "native",
    "new", "package", "private", "protected", "public", "return", "short", "static", "strictfp",
    "super", "switch", "synchronized", "this", "throw", "throws", "transient", "try", "var", "void",
    "volatile", "while", "true", "false", "null",
)

private data class Span(val start: Int, val end: Int, val keyword: Boolean, val string: Boolean, val comment: Boolean)

/** 轻量词法扫描：只识别关键字、字符串/字符字面量、注释，其余原样。 */
private fun scan(text: String): List<Span> {
    val spans = ArrayList<Span>()
    val n = text.length
    var i = 0
    while (i < n) {
        val c = text[i]
        when {
            c == '/' && i + 1 < n && text[i + 1] == '/' -> {
                var j = i
                while (j < n && text[j] != '\n') j++
                spans.add(Span(i, j, false, false, true))
                i = j
            }
            c == '/' && i + 1 < n && text[i + 1] == '*' -> {
                var j = text.indexOf("*/", i + 2)
                j = if (j < 0) n else j + 2
                spans.add(Span(i, j, false, false, true))
                i = j
            }
            c == '"' || c == '\'' -> {
                var j = i + 1
                while (j < n) {
                    val d = text[j]
                    if (d == '\\') { j += 2; continue }
                    if (d == c || d == '\n') { j++; break }
                    j++
                }
                spans.add(Span(i, j.coerceAtMost(n), false, true, false))
                i = j
            }
            c.isJavaIdentifierStart() -> {
                var j = i + 1
                while (j < n && text[j].isJavaIdentifierPart()) j++
                if (text.substring(i, j) in KEYWORDS) spans.add(Span(i, j, true, false, false))
                i = j
            }
            else -> i++
        }
    }
    return spans
}

/** 编辑器语法高亮：关键字 primary、字符串琥珀、注释 onSurfaceVariant 斜体。 */
class HighlightTransformation(
    private val keywordColor: Color,
    private val stringColor: Color,
    private val commentColor: Color,
) : VisualTransformation {
    override fun filter(text: AnnotatedString): TransformedText =
        TransformedText(apply(text), OffsetMapping.Identity)

    /** 在原文上叠加着色 span，光标与选区坐标保持不变。 */
    fun apply(text: AnnotatedString): AnnotatedString {
        val spans = scan(text.text)
        if (spans.isEmpty()) return text
        return buildAnnotatedString {
            append(text.text)
            text.spanStyles.forEach { addStyle(it.item, it.start, it.end) }
            spans.forEach { span ->
                val style = when {
                    span.keyword -> SpanStyle(color = keywordColor, fontWeight = FontWeight.Medium)
                    span.string -> SpanStyle(color = stringColor)
                    else -> SpanStyle(color = commentColor, fontStyle = FontStyle.Italic)
                }
                addStyle(style, span.start, span.end)
            }
        }
    }
}
