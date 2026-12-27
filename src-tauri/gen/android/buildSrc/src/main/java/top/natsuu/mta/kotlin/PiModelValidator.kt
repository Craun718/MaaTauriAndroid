package top.natsuu.mta.kotlin

import groovy.json.JsonSlurper
import java.io.File
import java.math.BigInteger

/** Checks the configured MaaFramework backend and filters model assets in the staged PI. */
object PiModelValidator {
    private val OCR_ONNX_REQUIRED_FILES = listOf("det.onnx", "rec.onnx", "keys.txt")
    private val NCNN_SUFFIXES = listOf(".ncnn.param", ".ncnn.bin", ".ncnn.json")
    private val MODEL_KINDS = listOf("ocr", "detect", "classify")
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

    fun validate(projectRoot: File, backend: InferenceBackend): List<String> {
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
        val adbControllerName = adbController?.get("name") as? String ?: "Android"
        val adbAttachedPaths = adbController?.let { stringList(it["attach_resource_path"]) }.orEmpty()

        val errors = mutableListOf<String>()
        for (resource in objectMapList(document["resource"])) {
            val resourcePaths = stringList(resource["path"])
            val allowedControllers = stringList(resource["controller"])
            if (allowedControllers.isNotEmpty() && adbControllerName !in allowedControllers) continue
            val combinedPaths = resourcePaths + adbAttachedPaths
            val modelDirs = combinedPaths.mapNotNull { modelRoot(root, it) }
            val resourceLabel = resource["name"] as? String ?: "<unnamed>"
            val ocrDirs = modelDirs.map { it.resolve("ocr") }
            val requiredOcr = if (backend == InferenceBackend.NCNN) OCR_NCNN_REQUIRED_FILES else OCR_ONNX_REQUIRED_FILES
            val missingOcr = requiredOcr.filter { file -> ocrDirs.none { it.resolve(file).isFile } }
            if (missingOcr.isNotEmpty()) {
                errors += "resource '$resourceLabel' requires ${backend.id} OCR files ${missingOcr.joinToString(", ")}"
            }
            errors += validateModelFormats(resourceLabel, modelDirs, backend)
            if (backend == InferenceBackend.ONNX) continue

            for (file in ocrDirs.flatMap(::sortedFiles)) {
                if (file.name in OCR_NCNN_SIDECAR_FILES) {
                    validateSidecar(root, file, requireInputShape = false)?.let(errors::add)
                }
            }

            errors += validateNcnnModels(root, modelDirs)
        }
        return errors.distinct()
    }

    fun prune(projectRoot: File, backend: InferenceBackend) {
        val root = projectRoot.canonicalFile
        val document = JsonSlurper().parse(root.resolve(PiPackage.INTERFACE_FILE)) as Map<*, *>
        val paths = objectMapList(document["resource"]).flatMap { stringList(it["path"]) } +
            objectMapList(document["controller"]).flatMap { stringList(it["attach_resource_path"]) }
        for (modelDir in paths.mapNotNull { modelRoot(root, it) }.distinct()) {
            for (kind in MODEL_KINDS) {
                for (file in sortedFiles(modelDir.resolve(kind))) {
                    if (!isOtherFormat(file.name, backend)) continue
                    check(file.delete()) { "Could not remove ${displayRelativePath(root, file)} from the staged Project Interface" }
                }
            }
        }
    }

    private fun isOtherFormat(name: String, backend: InferenceBackend): Boolean = when (backend) {
        InferenceBackend.NCNN -> name.endsWith(".onnx")
        InferenceBackend.ONNX -> NCNN_SUFFIXES.any { name.endsWith(it) }
    }

    private fun validateModelFormats(
        resource: String,
        modelDirs: List<File>,
        backend: InferenceBackend,
    ): List<String> = buildList {
        for (kind in MODEL_KINDS) {
            val modelPaths = modelDirs.flatMap { root ->
                sortedFiles(root.resolve(kind)).map { it.relativeTo(root).invariantSeparatorsPath }
            }.toSet()
            for (path in modelPaths.sorted()) {
                val suffix = if (backend == InferenceBackend.NCNN) ".onnx" else ".ncnn.param"
                val stem = path.removeSuffix(suffix)
                if (stem == path) continue
                val expected = if (backend == InferenceBackend.NCNN) "$stem.ncnn.param" else "$stem.onnx"
                if (expected !in modelPaths) {
                    add("resource '$resource' has $path but is missing model/$expected for ${backend.id}")
                }
            }
        }
    }

    private fun validateNcnnModels(root: File, modelDirs: List<File>): List<String> {
        val errors = mutableListOf<String>()
        for (modelDir in modelDirs) {
            for (file in MODEL_KINDS.flatMap { sortedFiles(modelDir.resolve(it)) }) {
                val fileName = file.name
                if (!fileName.endsWith(".ncnn.param")) continue
                val stem = fileName.removeSuffix(".ncnn.param")
                val ocr = isOcrNcnnParam(modelDir, file)
                val parent = file.parentFile ?: continue
                val binFile = parent.resolve("$stem.ncnn.bin")
                val jsonFile = parent.resolve("$stem.ncnn.json")
                val missing = buildList {
                    if (!binFile.isFile) add("$stem.ncnn.bin")
                    if (!ocr && !jsonFile.isFile) add("$stem.ncnn.json")
                }
                if (missing.isNotEmpty()) {
                    errors += "${displayRelativePath(root, file)} is missing ${missing.joinToString(", ")}"
                    continue
                }
                if (!ocr) validateSidecar(root, jsonFile, requireInputShape = true)?.let(errors::add)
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
        return relative.startsWith("ocr/") && (file.name == "det.ncnn.param" || file.name == "rec.ncnn.param")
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
            .filter { it.isFile }
            .sortedBy { it.invariantSeparatorsPath }
            .toList()

    private fun modelRoot(root: File, path: String): File? =
        root.resolve(path.replace('\\', '/')).resolve("model").canonicalFile
            .takeIf { it.toPath().startsWith(root.toPath()) }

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
