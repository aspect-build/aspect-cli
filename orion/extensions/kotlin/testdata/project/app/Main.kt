package demo.app

import com.google.common.collect.ImmutableList
import demo.lib.Util
import org.dup.shared.Widget

fun main() {
    println(ImmutableList.of(Util.name, Widget()))
}
