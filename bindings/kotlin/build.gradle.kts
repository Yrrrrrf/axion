plugins {
    kotlin("jvm") version "2.2.21"
    `maven-publish`
}

group = "io.github.yrrrrrf"
version = providers.gradleProperty("axionVersion").getOrElse("0.0.6-SNAPSHOT")

repositories {
    mavenCentral()
}

dependencies {
    implementation("com.google.code.gson:gson:2.13.2")
}

kotlin {
    compilerOptions {
        freeCompilerArgs.add("-Xjdk-release=17")
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}

java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
}

val axionExecutable = providers.gradleProperty("axionExecutable")
tasks.processResources {
    from(providers.gradleProperty("axionLicense").getOrElse("../../LICENSE")) {
        into("META-INF")
    }
    if (axionExecutable.isPresent) {
        from(axionExecutable.map { file(it) }) {
            into("io/github/yrrrrrf/axion/linux-x64")
            rename { "axion" }
        }
        doFirst {
            require(file(axionExecutable.get()).isFile) { "Axion executable is missing" }
        }
    }
}

publishing {
    publications {
        create<MavenPublication>("axion") {
            from(components["java"])
            pom {
                name = "Axion for Kotlin"
                description = "Run the Axion database API from Kotlin and Java"
                url = "https://github.com/Yrrrrrf/axion"
                licenses {
                    license {
                        name = "MIT"
                        url = "https://opensource.org/license/mit"
                    }
                }
            }
        }
    }
    repositories {
        maven {
            name = "bindings"
            url = uri(providers.gradleProperty("axionRepository").getOrElse("../dist/maven"))
        }
    }
}
