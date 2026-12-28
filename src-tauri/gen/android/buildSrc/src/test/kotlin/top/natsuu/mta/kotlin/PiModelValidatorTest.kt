package top.natsuu.mta.kotlin

import java.io.File
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class PiModelValidatorTest {
    @get:Rule
    val temporaryFolder = TemporaryFolder()

    private fun project(interfaceJson: String, files: Map<String, String> = emptyMap()): File {
        val root = temporaryFolder.newFolder()
        root.resolve("interface.json").writeText(interfaceJson)
        files.forEach { (path, content) ->
            root.resolve(path).apply {
                parentFile?.mkdirs()
                writeText(content)
            }
        }
        return root
    }

    private fun minimal(extra: String = ""): String = """
        {
            "interface_version": 2,
            "name": "demo",
            "label": "Demo",
            "resource": [{"name": "base", "path": ["./resource/base"]}],
            "task": [{"name": "Start", "entry": "Start"}]
            $extra
        }
    """.trimIndent()

    private val completeOcrFiles = mapOf(
        "resource/base/model/ocr/det.ncnn.param" to "param",
        "resource/base/model/ocr/det.ncnn.bin" to "bin",
        "resource/base/model/ocr/rec.ncnn.param" to "param",
        "resource/base/model/ocr/rec.ncnn.bin" to "bin",
        "resource/base/model/ocr/keys.txt" to "keys",
    )

    @Test
    fun passesOnnxOnlyResourcesWithoutChanges() {
        val root = project(
            minimal(),
            mapOf(
                "resource/base/model/ocr/det.onnx" to "det",
                "resource/base/model/ocr/rec.onnx" to "rec",
                "resource/base/model/ocr/keys.txt" to "keys",
            ),
        )

        assertTrue(PiModelValidator.validate(root, InferenceBackend.ONNX).isEmpty())
    }

    @Test
    fun acceptsCompleteNcnnOcrWithoutSidecarsAndCompleteNonOcrTriple() {
        val root = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/detect/yolo.ncnn.param" to "param",
                "resource/base/model/detect/yolo.ncnn.bin" to "bin",
                "resource/base/model/detect/yolo.ncnn.json" to """{"input_shape":[1,3,640,640]}""",
            ),
        )

        assertTrue(PiModelValidator.validate(root, InferenceBackend.NCNN).isEmpty())
    }

    @Test
    fun reportsMissingRequiredOcrFilesForConfiguredBackend() {
        val root = project(
            minimal(),
            mapOf(
                "resource/base/model/ocr/det.onnx" to "onnx",
                "resource/base/model/detect/yolo.ncnn.param" to "param",
                "resource/base/model/detect/yolo.ncnn.bin" to "bin",
                "resource/base/model/detect/yolo.ncnn.json" to """{"input_shape":[1,3,640,640]}""",
            ),
        )

        val errors = PiModelValidator.validate(root, InferenceBackend.NCNN)
        assertTrue(errors.any { it.contains("det.ncnn.param") && it.contains("base") })
    }

    @Test
    fun validatesOptionalOcrSidecarFp16Options() {
        val ignoredShapeRoot = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/ocr/det.ncnn.json" to """{"input_shape":[1,3,48,-1],"options":{"use_fp16_packed":true}}""",
            ),
        )
        assertTrue(PiModelValidator.validate(ignoredShapeRoot, InferenceBackend.NCNN).isEmpty())

        val root = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/ocr/det.ncnn.json" to """{"options":{"use_fp16_packed":"true"}}""",
            ),
        )

        val errors = PiModelValidator.validate(root, InferenceBackend.NCNN)
        assertTrue(errors.any { it.contains("det.ncnn.json") && it.contains("use_fp16_packed") })
    }

    @Test
    fun rejectsNonOcrModelMissingSidecarOrInvalidInputShape() {
        val missingRoot = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/detect/yolo.ncnn.param" to "param",
            ),
        )
        val missingErrors = PiModelValidator.validate(missingRoot, InferenceBackend.NCNN)
        assertTrue(missingErrors.any { it.contains("yolo.ncnn.bin") && it.contains("yolo.ncnn.json") })

        val badShapeRoot = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/detect/yolo.ncnn.param" to "param",
                "resource/base/model/detect/yolo.ncnn.bin" to "bin",
                "resource/base/model/detect/yolo.ncnn.json" to """{"input_shape":[2,3,640,640]}""",
            ),
        )
        val badShapeErrors = PiModelValidator.validate(badShapeRoot, InferenceBackend.NCNN)
        assertTrue(badShapeErrors.any { it.contains("input_shape") })
    }

    @Test
    fun validatesNamedOcrInItsOwnDirectoryAndAllowsRecognitionOnly() {
        val named = "resource/base/model/ocr/ja"
        val files = completeOcrFiles + mapOf(
            "$named/rec.ncnn.param" to "param",
            "$named/rec.ncnn.bin" to "bin",
            "$named/keys.txt" to "keys",
        )
        val valid = project(minimal(), files)
        assertTrue(PiModelValidator.validate(valid, InferenceBackend.NCNN).isEmpty())
        val invalid = project(minimal(), files + ("$named/rec.ncnn.json" to "[]"))
        assertTrue(PiModelValidator.validate(invalid, InferenceBackend.NCNN).any {
            it.contains("ocr/ja/rec.ncnn.json")
        })
        val missingKeys = project(minimal(), files - "$named/keys.txt")
        assertTrue(PiModelValidator.validate(missingKeys, InferenceBackend.NCNN).any {
            it.contains("ocr/ja/keys.txt")
        })
    }

    @Test
    fun ignoresNonFrameworkModelsUnderOcrDirectory() {
        val root = project(
            minimal(),
            completeOcrFiles + mapOf(
                "resource/base/model/ocr/custom.ncnn.param" to "param",
                "resource/base/model/ocr/custom.ncnn.json" to "{}",
            ),
        )
        assertTrue(PiModelValidator.validate(root, InferenceBackend.NCNN).isEmpty())
    }

    @Test
    fun validatesOverlayResourcePathsTogetherWhileKeepingNcnnPairsCoLocated() {
        val overlayInterface = """{
            "interface_version": 2,
            "resource": [{"name": "base", "path": ["./resource/base", "./resource/overlay"]}]
        }"""
        val partialOverlay = project(
            overlayInterface,
            completeOcrFiles + mapOf(
                "resource/overlay/model/ocr/rec.ncnn.param" to "override-param",
                "resource/overlay/model/ocr/rec.ncnn.bin" to "override-bin",
                "resource/base/model/detect/yolo.onnx" to "onnx",
                "resource/overlay/model/detect/yolo.ncnn.param" to "param",
                "resource/overlay/model/detect/yolo.ncnn.bin" to "bin",
                "resource/overlay/model/detect/yolo.ncnn.json" to """{"input_shape":[1,3,640,640]}""",
            ),
        )
        assertTrue(PiModelValidator.validate(partialOverlay, InferenceBackend.NCNN).isEmpty())
        assertTrue(
            PiModelValidator.validate(
                project(
                    overlayInterface,
                    mapOf(
                        "resource/base/model/ocr/det.onnx" to "det",
                        "resource/base/model/ocr/rec.onnx" to "rec",
                        "resource/base/model/ocr/keys.txt" to "keys",
                        "resource/base/model/detect/yolo.onnx" to "onnx",
                        "resource/overlay/model/detect/yolo.ncnn.param" to "param",
                        "resource/overlay/model/detect/yolo.ncnn.bin" to "bin",
                        "resource/overlay/model/detect/yolo.ncnn.json" to """{"input_shape":[1,3,640,640]}""",
                    ),
                ),
                InferenceBackend.ONNX,
            ).isEmpty(),
        )

        val splitPair = project(
            overlayInterface,
            mapOf(
                "resource/base/model/ocr/det.ncnn.param" to "param",
                "resource/overlay/model/ocr/det.ncnn.bin" to "bin",
                "resource/overlay/model/ocr/rec.ncnn.param" to "param",
                "resource/overlay/model/ocr/rec.ncnn.bin" to "bin",
                "resource/overlay/model/ocr/keys.txt" to "keys",
            ),
        )
        val splitErrors = PiModelValidator.validate(splitPair, InferenceBackend.NCNN)
        assertTrue(splitErrors.any { it.contains("det.ncnn.bin") })
    }

    @Test
    fun prunesOnlyFrameworkModelsForTheOtherBackend() {
        val ocrRoot = "resource/base/model/ocr"
        val files = completeOcrFiles + mapOf(
            "$ocrRoot/det.onnx" to "det",
            "$ocrRoot/rec.onnx" to "rec",
            "agent/model.onnx" to "agent-owned",
        )
        for ((backend, retained, removed) in listOf(
            Triple(InferenceBackend.ONNX, "rec.onnx", "rec.ncnn.param"),
            Triple(InferenceBackend.NCNN, "rec.ncnn.param", "rec.onnx"),
        )) {
            val root = project(minimal(), files)
            assertTrue(PiModelValidator.validate(root, backend).isEmpty())
            PiModelValidator.prune(root, backend)
            assertTrue(root.resolve("$ocrRoot/$retained").isFile)
            assertTrue(!root.resolve("$ocrRoot/$removed").exists())
            assertTrue(root.resolve("$ocrRoot/keys.txt").isFile)
            assertTrue(root.resolve("agent/model.onnx").isFile)
        }
    }

    @Test
    fun reportsModelsThatHaveNoEquivalentForTheConfiguredBackend() {
        val root = project(
            minimal(),
            completeOcrFiles + mapOf("resource/base/model/detect/yolo.onnx" to "model"),
        )
        val errors = PiModelValidator.validate(root, InferenceBackend.NCNN)
        assertTrue(errors.any { it.contains("base") && it.contains("model/detect/yolo.ncnn.param") })
    }

    @Test
    fun usesOnlyFirstAdbControllerAttachmentsAndIgnoresOtherControllers() {
        val root = project(
            """{
                "interface_version": 2,
                "controller": [
                    {"name": "PC", "type": "Win32", "attach_resource_path": ["./resource/win32"]},
                    {"name": "ADB", "type": "Adb", "attach_resource_path": ["./resource/adb"]}
                ],
                "resource": [{"name": "base", "path": ["./resource/base"]}]
            }""",
            mapOf(
                "resource/base/model/ocr/det.onnx" to "det",
                "resource/base/model/ocr/rec.onnx" to "rec",
                "resource/base/model/ocr/keys.txt" to "keys",
                "resource/win32/model/detect/pc.ncnn.param" to "param",
            ),
        )
        assertTrue(PiModelValidator.validate(root, InferenceBackend.ONNX).isEmpty())

        val splitAdbRoot = project(
            """{
                "interface_version": 2,
                "controller": [
                    {"name": "ADB", "type": "Adb", "attach_resource_path": ["./resource/adb"]}
                ],
                "resource": [{"name": "base", "path": ["./resource/base"]}]
            }""",
            mapOf(
                "resource/base/model/detect/yolo.ncnn.param" to "param",
                "resource/base/model/detect/yolo.ncnn.bin" to "bin",
                "resource/base/model/detect/yolo.ncnn.json" to """{"input_shape":[1,3,640,640]}""",
                "resource/adb/model/ocr/det.ncnn.param" to "param",
                "resource/adb/model/ocr/det.ncnn.bin" to "bin",
                "resource/adb/model/ocr/rec.ncnn.param" to "param",
                "resource/adb/model/ocr/rec.ncnn.bin" to "bin",
                "resource/adb/model/ocr/keys.txt" to "keys",
            ),
        )
        assertTrue(PiModelValidator.validate(splitAdbRoot, InferenceBackend.NCNN).isEmpty())
    }
}
