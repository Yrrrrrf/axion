package io.github.yrrrrrf.axion.examples

import io.github.yrrrrrf.axion.Axion
import kotlin.system.exitProcess

fun main(args: Array<String>) {
    exitProcess(Axion.runFull(args.toList()))
}
