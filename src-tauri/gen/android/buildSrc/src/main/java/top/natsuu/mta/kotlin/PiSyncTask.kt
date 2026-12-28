package top.natsuu.mta.kotlin

import java.io.File
import javax.inject.Inject
import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputDirectory
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.TaskAction
import org.gradle.process.ExecOperations

/**
 * Builds the Project Interface tree that gets packed into `assets/pi.zip`.
 *
 * The copy set comes from [PiPackage], so the profile no longer lists what to pack; its
 * `pi_include` can only add, and a path the protocol declares but the source project
 * lacks fails the build instead of producing an APK that cannot load its own interface.
 */
abstract class PiSyncTask @Inject constructor(private val execOperations: ExecOperations) : DefaultTask() {
    @get:InputFile
    @get:Optional
    @get:PathSensitive(PathSensitivity.NONE)
    abstract val modelConverter: RegularFileProperty

    @get:InputFile
    @get:Optional
    @get:PathSensitive(PathSensitivity.NONE)
    abstract val modelConverterRequirements: RegularFileProperty

    @get:InputDirectory
    @get:PathSensitive(PathSensitivity.RELATIVE)
    abstract val projectRoot: DirectoryProperty

    @get:Input
    abstract val extraEntries: ListProperty<String>

    @get:Input
    abstract val backend: Property<InferenceBackend>

    @get:Input
    @get:Optional
    abstract val mirrorchyanRid: Property<String>

    @get:OutputDirectory
    abstract val destination: DirectoryProperty

    @TaskAction
    fun sync() {
        val source = projectRoot.get().asFile
        val plan = PiPackage.plan(source, extraEntries.get())
        if (plan.missing.isNotEmpty()) {
            throw GradleException(
                buildString {
                    append("the Project Interface declares paths that do not exist:\n")
                    plan.missing.sorted().forEach { append("  - ").append(it).append('\n') }
                    append("source: ").append(source.invariantSeparatorsPath)
                },
            )
        }

        val target = destination.get().asFile
        target.deleteRecursively()
        target.mkdirs()
        for (entry in plan.entries) {
            copy(source.resolve(entry), target.resolve(entry))
        }
        if (mirrorchyanRid.isPresent) {
            val rid = mirrorchyanRid.get()
            PiMetadataOverride.mirrorchyanRid(target.resolve(PiPackage.INTERFACE_FILE), rid)
        }
        if (modelConverter.isPresent) {
            val modelRoots = PiModelValidator.androidModelRoots(target)
            if (modelRoots.isNotEmpty()) {
                execOperations.exec {
                    executable("python3")
                    args(modelConverter.get().asFile.absolutePath)
                    args(modelRoots.map { it.absolutePath })
                }
            }
        }
        val modelErrors = PiModelValidator.validate(target, backend.get())
        if (modelErrors.isNotEmpty()) {
            throw GradleException(
                buildString {
                    append("the Project Interface contains invalid or incomplete ${backend.get().id} models:\n")
                    modelErrors.forEach { append("  - ").append(it).append('\n') }
                    append("source: ").append(source.invariantSeparatorsPath)
                },
            )
        }
        PiModelValidator.prune(target, backend.get())
    }

    private fun copy(from: File, to: File) {
        if (from.isDirectory) {
            to.mkdirs()
            from.listFiles()?.forEach { child ->
                if (isDevelopmentArtifact(child.name)) return@forEach
                copy(child, to.resolve(child.name))
            }
        } else {
            to.parentFile?.mkdirs()
            from.copyTo(to, overwrite = true)
        }
    }

    /**
     * Development leftovers that must never reach the device. Upstream's release builder
     * filters the same set out of the Agent payload (`shouldCopyAgentPath`).
     */
    private fun isDevelopmentArtifact(name: String): Boolean {
        val lower = name.lowercase()
        return lower == "__pycache__" ||
            lower == ".git" ||
            lower == "node_modules" ||
            lower == ".venv" ||
            lower.endsWith(".pyc") ||
            lower.endsWith(".pyo")
    }
}
