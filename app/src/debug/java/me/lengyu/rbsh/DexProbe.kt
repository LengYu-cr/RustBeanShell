package me.lengyu.rbsh

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.graphics.Outline
import android.view.View
import android.view.ViewOutlineProvider
import com.android.dx.DexMaker
import com.android.dx.TypeId
import dalvik.system.InMemoryDexClassLoader
import java.io.File
import java.lang.reflect.Modifier
import java.nio.ByteBuffer

/**
 * P0-0 自检：确认 app/libs 里的 dexmaker + dalvik-dx 能在真机上
 * 生成一个 ViewOutlineProvider 子类、用宿主 App loader 加载并实例化。
 *
 * 触发：adb shell am broadcast -a me.lengyu.rbsh.PROBE -p me.lengyu.rbsh
 * 结果：files/probe.txt（外部私有目录同写一份）
 */
class DexProbe : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        val pending = goAsync()
        Thread {
            val report = try {
                selfTest(context)
            } catch (t: Throwable) {
                "RESULT FAIL\n${t.javaClass.name}: ${t.message}"
            }
            for (dir in listOfNotNull(context.getExternalFilesDir(null), context.filesDir)) {
                runCatching { File(dir, "probe.txt").writeText(report) }
            }
            pending.finish()
        }.start()
    }

    private fun selfTest(context: Context): String {
        val sb = StringBuilder()

        val parent = TypeId.get(ViewOutlineProvider::class.java)
        val gen = TypeId.get<ViewOutlineProvider>("Lrbsh/probe/GenOutline;")
        val dm = DexMaker()
        dm.declare(gen, "GenOutline.java", Modifier.PUBLIC, parent)

        // <init>() { super(); }
        val ctor = dm.declare(gen.getConstructor(), Modifier.PUBLIC)
        ctor.invokeDirect(parent.getConstructor(), null, ctor.getThis(gen))
        ctor.returnVoid()

        // getOutline(View, Outline) { }
        // declare 必须用「生成类」作为 declaring type：用父类的 MethodId 声明会撞
        // Undeclared type Landroid/view/ViewOutlineProvider; declares members: []
        val getOutline = dm.declare(
            gen.getMethod(
                TypeId.VOID,
                "getOutline",
                TypeId.get(View::class.java),
                TypeId.get(Outline::class.java)
            ),
            Modifier.PUBLIC
        )
        getOutline.returnVoid()

        val dex = dm.generate()
        sb.appendLine("dex=${dex.size}B")

        // parent 必须是宿主 App loader：null 会退化成 boot loader，看不见 App 类
        val loader = InMemoryDexClassLoader(ByteBuffer.wrap(dex), context.classLoader)
        val cls = Class.forName("rbsh.probe.GenOutline", true, loader)
        sb.appendLine("loader=${loader.javaClass.name}")
        sb.appendLine("class=${cls.name}")
        sb.appendLine("super=${cls.superclass?.name}")
        sb.appendLine("assignable=${ViewOutlineProvider::class.java.isAssignableFrom(cls)}")

        val inst = cls.getDeclaredConstructor().newInstance()
        cls.getMethod("getOutline", View::class.java, Outline::class.java).invoke(inst, null, null)
        sb.appendLine("instance=${inst.javaClass.name}")
        sb.appendLine("RESULT PASS")
        return sb.toString()
    }
}
