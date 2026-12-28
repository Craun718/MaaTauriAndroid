package top.natsuu.mta.kotlin

import groovy.json.JsonSlurper
import java.io.File
import java.math.BigInteger

/** Checks the configured MaaFramework backend and filters model assets in the staged PI. */
object PiModelValidator {
    private val OCR_ONNX_REQUIRED_FILES = listOf("det.onnx", "rec.onnx", "keys.txt")
    private val NCNN_PAIR_SUFFIXES = listOf(".ncnn.param", ".ncnn.bin")
    private val NCNN_SUFFIXES = NCNN_PAIR_SUFFIXES + ".ncnn.json"
    private val MODEL_SUFFIXES = NCNN_SUFFIXES + ".onnx"
    private val OCR_MODEL_NAMES = setOf("det", "rec")
    private val NON_OCR_MODEL_KINDS = listOf("detect", "classify")
    private val MODEL_KINDS = listOf("ocr") + NON_OCR_MODEL_KINDS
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

        val errors = mutableListOf<String>()
        for ((resourceLabel, modelDirs) in androidResources(root, document)) {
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
                    if (kind == "ocr" && modelName(file.name) !in OCR_MODEL_NAMES) continue
                    if (!isOtherFormat(file.name, backend)) continue
                    check(file.delete()) { "Could not remove ${displayRelativePath(root, file)} from the staged Project Interface" }
                }
            }
        }
    }

    fun androidModelRoots(projectRoot: File): List<File> {
        val root = projectRoot.canonicalFile
        val document = JsonSlurper().parse(root.resolve(PiPackage.INTERFACE_FILE)) as? Map<*, *>
            ?: return emptyList()
        return androidResources(root, document).flatMap { it.second }.distinct()
    }

    private fun androidResources(root: File, document: Map<*, *>): List<Pair<String, List<File>>> {
        val adbController = objectMapList(document["controller"]).firstOrNull { controller ->
            (controller["type"] as? String)?.equals("Adb", ignoreCase = true) == true
        }
        val controllerName = adbController?.get("name") as? String ?: "Android"
        val attached = adbController?.let { stringList(it["attach_resource_path"]) }.orEmpty()
        return objectMapList(document["resource"]).mapNotNull { resource ->
            val allowedControllers = stringList(resource["controller"])
            if (allowedControllers.isNotEmpty() && controllerName !in allowedControllers) return@mapNotNull null
            val name = resource["name"] as? String ?: "<unnamed>"
            name to (stringList(resource["path"]) + attached).mapNotNull { modelRoot(root, it) }.distinct()
        }
    }

    private fun modelName(fileName: String): String? =
        MODEL_SUFFIXES.firstOrNull { fileName.endsWith(it) }?.let { fileName.removeSuffix(it) }

    private fun ncnnModelName(fileName: String, includeSidecar: Boolean): String? {
        val suffixes = if (includeSidecar) NCNN_SUFFIXES else NCNN_PAIR_SUFFIXES
        return suffixes.firstOrNull { fileName.endsWith(it) }?.let { fileName.removeSuffix(it) }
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
            val directories = linkedMapOf<String, MutableSet<String>>()
            for (modelDir in modelDirs) {
                for (file in sortedFiles(modelDir.resolve(kind))) {
                    val relativeDir = file.parentFile.relativeTo(modelDir).invariantSeparatorsPath
                    directories.getOrPut(relativeDir) { linkedSetOf() }.add(file.name)
                }
            }
            for (relativeDir in directories.keys.sorted()) {
                val fileNames = directories.getValue(relativeDir)
                val modelNames = fileNames.mapNotNull { modelName(it) }.toSet()
                val wanted = if (kind == "ocr") modelNames.intersect(OCR_MODEL_NAMES) else modelNames
                if (wanted.isEmpty()) continue
                if (kind == "ocr") {
                    val names = (wanted + "rec").sorted()
                    val required = when (backend) {
                        InferenceBackend.NCNN -> names.flatMap { listOf("$it.ncnn.param", "$it.ncnn.bin") } + "keys.txt"
                        InferenceBackend.ONNX -> names.map { "$it.onnx" } + "keys.txt"
                    }
                    val missing = required.filterNot { it in fileNames }
                    if (missing.isNotEmpty()) {
                        val files = missing.joinToString(", ") { "model/$relativeDir/$it" }
                        add("resource '$resource' is missing $files for ${backend.id}")
                    }
                } else {
                    for (name in wanted.sorted()) {
                        val required = when (backend) {
                            InferenceBackend.NCNN -> NCNN_SUFFIXES.map { "$name$it" }
                            InferenceBackend.ONNX -> listOf("$name.onnx")
                        }
                        val missing = required.filterNot { it in fileNames }
                        if (missing.isNotEmpty()) {
                            val files = missing.joinToString(", ") { "model/$relativeDir/$it" }
                            add("resource '$resource' is missing $files for ${backend.id}")
                        }
                    }
                }
            }
        }
    }

    private fun validateNcnnModels(root: File, modelDirs: List<File>): List<String> {
        val errors = mutableListOf<String>()
        for (modelDir in modelDirs) {
            for ((directory, entries) in sortedFiles(modelDir.resolve("ocr")).groupBy { it.parentFile }) {
                val names = entries.mapNotNull { ncnnModelName(it.name, includeSidecar = false) }
                    .filter { it in OCR_MODEL_NAMES }
                    .toSortedSet()
                for (stem in names) {
                    val missing = NCNN_PAIR_SUFFIXES.map { "$stem$it" }
                        .filterNot { directory.resolve(it).isFile }
                    if (missing.isNotEmpty()) {
                        errors += "${displayRelativePath(root, directory)}/$stem is missing ${missing.joinToString(", ")}"
                    }
                }
            }
            for (kind in NON_OCR_MODEL_KINDS) {
                for ((directory, entries) in sortedFiles(modelDir.resolve(kind)).groupBy { it.parentFile }) {
                    val names = entries.mapNotNull { ncnnModelName(it.name, includeSidecar = true) }
                        .toSortedSet()
                    for (stem in names) {
                        val missing = NCNN_SUFFIXES.map { "$stem$it" }
                            .filterNot { directory.resolve(it).isFile }
                        if (missing.isNotEmpty()) {
                            errors += "${displayRelativePath(root, directory)}/$stem is missing ${missing.joinToString(", ")}"
                            continue
                        }
                        validateSidecar(root, directory.resolve("$stem.ncnn.json"), requireInputShape = true)
                            ?.let(errors::add)
                    }
                }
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
