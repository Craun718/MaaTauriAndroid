package top.natsuu.mta.kotlin

import groovy.json.JsonSlurper
import java.io.File
import java.math.BigInteger

/**
 * Validates NCNN model assets against MaaFramework v6.0.0-beta.3's Android NCNN CPU
 * rules before they are packed into `assets/pi.zip`.
 *
 * Resources with no `*.ncnn.param` under their `model/` trees remain on
 * ONNXRuntime and are left untouched here. Once any `*.ncnn.param` appears in a
 * resource (or in the first `Adb` controller's `attach_resource_path`), the
 * resource switches to NCNN with no ONNX fallback:
 * - `model/ocr/` must contain `det.ncnn.param/.bin`, `rec.ncnn.param/.bin`,
 *   and `keys.txt`; `det.ncnn.json` / `rec.ncnn.json` are optional sidecars.
 * - Every other `<stem>.ncnn.param` under `model/` must have sibling
 *   `<stem>.ncnn.bin` and `<stem>.ncnn.json`, with `input_shape: [1, C, H, W]`.
 * - Any present `.ncnn.json` must be a valid JSON object whose optional
 *   `options.use_fp16_*` flags are booleans; non-OCR sidecars must also carry
 *   a valid `input_shape: [1, C, H, W]`, while OCR sidecars ignore `input_shape`.
 */
object PiModelValidator {
    private val OCR_NCNN_REQUIRED_FILES = listOf(
        "det.ncnn.param",
        "det.ncnn.bin",
        "rec.ncnn.param",
        "rec.ncnn.bin",
        "keys.txt",
    )
    private val OCR_NCNN_SIDECAR_FILES = listOf("det.ncnn.json", "rec.ncnn.json")
    private val NCNN_FP16_OPTION_KEYS = listOf(
        "use_fp16_packed",
        "use_fp16_storage",
        "use_fp16_arithmetic",
    )

    fun validate(projectRoot: File): List<String> {
        val root = projectRoot.canonicalFile
        val interfaceFile = root.resolve(PiPackage.INTERFACE_FILE)
        if (!interfaceFile.isFile) {
            return emptyList()
        }
        val parsed = JsonSlurper().parse(interfaceFile)
        val document = parsed as? Map<*, *>
            ?: return listOf("${PiPackage.INTERFACE_FILE} must contain a JSON object")

        val adbController = objectMapList(document["controller"]).firstOrNull { controller ->
            (controller["type"] as? String)?.equals("Adb", ignoreCase = true) == true
        }
        val adbControllerName = adbController?.get("name") as? String
        val adbAttachedPaths = adbController?.let { stringList(it["attach_resource_path"]) }.orEmpty()

        val errors = mutableListOf<String>()
        for (resource in objectMapList(document["resource"])) {
            val resourcePaths = stringList(resource["path"])
            val allowedControllers = stringList(resource["controller"])
            val matchesAdb = adbController != null && (
                allowedControllers.isEmpty() ||
                    (adbControllerName != null && adbControllerName in allowedControllers)
                )
            val combinedPaths = if (matchesAdb) resourcePaths + adbAttachedPaths else resourcePaths
            val trigger = findNcnnTrigger(root, combinedPaths) ?: continue

            val ocrDirs = combinedPaths.map { resolveResourcePath(root, it).resolve("model/ocr") }
            val missingOcr = OCR_NCNN_REQUIRED_FILES.filter { file ->
                ocrDirs.none { dir -> dir.resolve(file).isFile }
            }
            if (missingOcr.isNotEmpty()) {
                val resourceLabel = (resource["name"] as? String)?.takeIf { it.isNotBlank() } ?: "<unnamed>"
                errors += "resource '$resourceLabel' is missing OCR NCNN files ${missingOcr.joinToString(", ")} " +
                    "(NCNN backend selected by $trigger; NCNN has no ONNX fallback)"
            }

            for (ocrDir in ocrDirs) {
                for (sidecar in OCR_NCNN_SIDECAR_FILES) {
                    val file = ocrDir.resolve(sidecar)
                    if (file.isFile) {
                        validateSidecar(root, file, requireInputShape = false)?.let(errors::add)
                    }
                }
            }

            errors += validateNonOcrModels(root, combinedPaths)
        }
        return errors.distinct()
    }

    private fun findNcnnTrigger(root: File, paths: List<String>): String? {
        for (relative in paths) {
            val modelDir = resolveResourcePath(root, relative).resolve("model")
            if (!modelDir.isDirectory) continue
            val match = sortedFiles(modelDir).firstOrNull { file ->
                file.name.endsWith(".ncnn.param")
            }
            if (match != null) {
                return displayRelativePath(root, match)
            }
        }
        return null
    }

    private fun validateNonOcrModels(root: File, paths: List<String>): List<String> {
        val errors = mutableListOf<String>()
        for (relative in paths) {
            val modelDir = resolveResourcePath(root, relative).resolve("model")
            if (!modelDir.isDirectory) continue
            for (file in sortedFiles(modelDir)) {
                if (!file.name.endsWith(".ncnn.param")) continue
                if (isOcrNcnnParam(modelDir, file)) continue
                val stem = file.name.removeSuffix(".ncnn.param")
                val parent = file.parentFile ?: continue
                val binFile = parent.resolve("$stem.ncnn.bin")
                val jsonFile = parent.resolve("$stem.ncnn.json")
                val missing = buildList {
                    if (!binFile.isFile) add("$stem.ncnn.bin")
                    if (!jsonFile.isFile) add("$stem.ncnn.json")
                }
                if (missing.isNotEmpty()) {
                    errors += "${displayRelativePath(root, file)} is missing ${missing.joinToString(", ")} " +
                        "(expect .ncnn.param/.ncnn.bin/.ncnn.json)"
                    continue
                }
                validateSidecar(root, jsonFile, requireInputShape = true)?.let(errors::add)
            }
        }
        return errors
    }

    private fun validateSidecar(
        root: File,
        file: File,
        requireInputShape: Boolean,
    ): String? {
        val display = displayRelativePath(root, file)
        val parsed = runCatching { JsonSlurper().parse(file) }.getOrElse { error ->
            return "$display is not valid JSON: ${error.message}"
        }
        val map = parsed as? Map<*, *>
            ?: return "$display must contain a JSON object"

        if (requireInputShape) {
            if (!map.containsKey("input_shape")) {
                return "$display is missing required input_shape [1, C, H, W]"
            }
            val dims = map["input_shape"] as? List<*>
                ?: return "$display has invalid input_shape: expected [1, C, H, W]"
            val valid = dims.size == 4 &&
                isOne(dims[0]) &&
                dims.all(::isPositiveInteger)
            if (!valid) {
                return "$display has invalid input_shape: expected [1, C, H, W] with positive integers"
            }
        }

        if (map.containsKey("options")) {
            val options = map["options"] as? Map<*, *>
                ?: return "$display options must be a JSON object"
            for (key in NCNN_FP16_OPTION_KEYS) {
                if (options.containsKey(key) && options[key] !is Boolean) {
                    return "$display options.$key must be a boolean"
                }
            }
        }
        return null
    }

    private fun isOcrNcnnParam(modelDir: File, file: File): Boolean {
        val relative = file.toRelativeString(modelDir).replace('\\', '/')
        return relative == "ocr/det.ncnn.param" || relative == "ocr/rec.ncnn.param"
    }

    private fun isPositiveInteger(value: Any?): Boolean = when (value) {
        is Int -> value > 0
        is Long -> value > 0L
        is BigInteger -> value > BigInteger.ZERO
        else -> false
    }

    private fun isOne(value: Any?): Boolean = when (value) {
        is Int -> value == 1
        is Long -> value == 1L
        is BigInteger -> value == BigInteger.ONE
        else -> false
    }

    private fun sortedFiles(dir: File): List<File> =
        dir.walkTopDown()
            .onEnter { true }
            .filter { it.isFile }
            .sortedBy { it.invariantSeparatorsPath }
            .toList()

    private fun resolveResourcePath(root: File, path: String): File {
        val candidate = File(path)
        return if (candidate.isAbsolute) candidate else root.resolve(path)
    }

    private fun displayRelativePath(root: File, file: File): String =
        runCatching { file.canonicalFile.toRelativeString(root).replace('\\', '/') }
            .getOrDefault(file.invariantSeparatorsPath)

    private fun objectMapList(value: Any?): List<Map<*, *>> = when (value) {
        is List<*> -> value.filterIsInstance<Map<*, *>>()
        else -> emptyList()
    }

    private fun stringList(value: Any?): List<String> = when (value) {
        is String -> listOf(value)
        is List<*> -> value.filterIsInstance<String>()
        else -> emptyList()
    }
}
