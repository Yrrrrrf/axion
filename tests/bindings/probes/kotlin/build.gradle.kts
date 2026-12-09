plugins {
    kotlin("jvm") version "2.2.21"
}

repositories {
    maven {
        url = uri(providers.gradleProperty("axionRepository").get())
        content { includeGroup("io.github.yrrrrrf") }
    }
    mavenCentral()
}

dependencies {
    implementation("io.github.yrrrrrf:axion-kotlin:${providers.gradleProperty("axionVersion").get()}")
}

kotlin {
    compilerOptions.jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
}

java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
}

tasks.register<Sync>("runtime") {
    from(tasks.jar)
    from(configurations.runtimeClasspath)
    into(layout.buildDirectory.dir("runtime"))
}
