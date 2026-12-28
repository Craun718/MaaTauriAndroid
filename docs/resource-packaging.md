# 资源接入

MaaTauriAndroid 本身不包含业务资源。资源开发者写好 Project Interface 之后，用一份 TOML profile 告诉本仓库「资源在哪、包名叫什么、agent 怎么拉起」，再出 APK。

资源在**构建期**打进 APK。换资源就要重新出包，不能在设备上换一份 `interface.json` 接着用。

开发资源前请先读 [Project Interface V2 协议](https://github.com/MaaXYZ/MaaFramework/blob/main/docs/zh_cn/3.3-ProjectInterfaceV2%E5%8D%8F%E8%AE%AE.md)。本应用面向发布后的配置与运行；写 Pipeline、对识别请用 MaaFramework 提供的调试工具。

配方字段的完整注释见 [`pi-profile.sample.toml`](../src-tauri/profiles/pi-profile.sample.toml)。

## 环境

- JDK 17、Android SDK
- Python 3.11+、CMake 3.28+、Ninja
- 一份 `interface_version` 为 `2` 的资源项目
- `arm64-v8a` 设备或镜像（x86_64 构建需显式选择 ABI 并提供对应 runtime）

先按 profile 的推理后端和目标 ABI 准备 MaaFramework 原生库。

```bash
scripts/setup.sh                  # arm64-v8a, ONNX
scripts/setup.sh x86_64 onnx      # x86_64, ONNX
scripts/setup.sh arm64-v8a ncnn    # arm64-v8a, NCNN
scripts/setup.sh x86_64 ncnn      # x86_64, NCNN
python3 scripts/build_maafw.py --profile /absolute/path/to/your-pi-profile.toml
```

## 打包配方

把 `pi-profile.sample.toml` 拷到仓库外改好，然后：

```properties
# src-tauri/gen/android/local.properties（不进 git）
pi.profile=/absolute/path/to/your-pi-profile.toml
```

或设环境变量 `PI_PROFILE`、传 Gradle 属性 `-Ppi.profile`。`pi.profile` 的读取顺序是 Gradle 属性、`local.properties`、`PI_PROFILE`。`pi_assets` 必须是包含 `interface.json` 的目录。

TOML profile 使用 snake_case 键。相对 `pi_assets` 和 `bundle` 路径相对**配方文件自己所在的目录**；相对 `maa_dir` 路径相对**仓库根**。

“概要”和“关于”的资源版本统一显示构建环境提供的 `MTA_RESOURCE_TAG`，不读取 `interface.json` 的 `version`；字符串首尾空白会被去除。CI 的 `scripts/build-resource.py` 在资源准备完成后，从本次资源 checkout 解析 HEAD 的 Git tag，没有 tag 时使用短 commit hash，通过 `GITHUB_ENV` 传给后续 APK 构建，并在日志中打印资源 ID 和构建标识。解析或导出失败会终止 CI。该标识在 Rust 编译时写入，改变环境变量会触发重新生成。

本地打包须在构建命令前显式设置 `MTA_RESOURCE_TAG`，值取资源 checkout 的 HEAD tag，无 tag 时取短 commit hash，例如 `MTA_RESOURCE_TAG=v1.2.3 python3 scripts/build_apk.py --profile /absolute/path/to/your-pi-profile.toml`。未提供变量时仍允许构建，但资源版本显示“未知”。

使用 PI profile 打包的 APK，其 Android `versionName` 同样取去除首尾空白后的 `MTA_RESOURCE_TAG`，让系统「应用信息」和安装界面显示资源版本；未提供或值为空时为 `unknown`。不使用 profile 的独立 MTA 壳包继续使用 Tauri 配置的 MTA 版本。`versionCode` 仍按 Tauri 现有规则生成，这里的显示版本调整不改变其升级排序规则。

最小例子：

```toml
pi_assets = "/path/to/your-pi"

resource_id = "yourpi"   # 拼成 top.natsuu.mta.yourpi
app_name = "Your PI"
# enable_root = true
# enable_shizuku = true
# mirrorchyan_rid = "your-mirrorchyan-id"  # 可选；不写则用 interface.json 的值
```

`resource_id` 只收小写字母、数字、下划线，且不能以数字开头；省略时是 `fixture`。可选的 `app_name` 设置 Android 桌面图标名称和 Activity 标题；省略时构建使用 `MaaTauriAndroid`。

顶层布尔值 `enable_root` 和 `enable_shizuku` 控制 APK 可使用的提权后端。两项分别默认 `true`，未使用 profile 的构建也启用两种后端。仅需 Root 时设置 `enable_shizuku = false`，仅需 Shizuku 时设置 `enable_root = false`。非布尔值或两项同时为 `false` 会中止 Gradle 构建。

首页在两种模式均启用时提供选择器，单开时直接显示该模式的状态和授权操作。覆盖安装后，如果旧偏好指向已禁用的模式，应用会使用唯一启用的模式并保留旧偏好。Root 仍需用户手动发起授权。各资源 APK 可继续复用同一份前端产物，原生服务和打包依赖仍随 APK 提供。

验收时用相同的 application ID 和签名分别打双开、仅 Root、仅 Shizuku 三个包。先在双开包中保存一种模式，再覆盖安装只启用另一种模式的包，检查首页状态和授权入口。仅 Root 包还需确认启动时没有自动弹出 su 授权框，且可从计划任务页申请权限。覆盖装回双开包后，应恢复之前保存的模式。交换两种模式再验一遍。

可选的 `virtual_display_orientation` 设置任务开始前创建的虚拟屏方向，只接受 `"landscape"` 或 `"portrait"`；竖屏会创建 `720x1280`，横屏保持 `1280x720`。省略时默认横屏。值不合法会让构建直接失败，因为虚拟屏不能在 MaaFW 已经缓存 display ID 后再改方向。`maa_dir` 可指定自备的单后端 MaaFramework 目录。默认从 `.cache/maafw-android/<版本>/<后端>/<ABI>/` 取库，自备目录的 ABI 子目录需要带 `.maafw-version` 和 `.inference-backend` 标记。

可选的 `mirrorchyan_rid` 设置 MirrorChyan 更新资源 ID。构建时如果 profile 写了这个字段，出包会覆盖打包后 `interface.json` 里的同名值；没写就沿用 `interface.json` 的 `mirrorchyan_rid`。它和 `resource_id` 无关联，大小写、下划线等按 MirrorChyan 的规则写就行。

`pi_include` 只能**额外**加：它列出的是 `interface.json` 推导集合之外、还需要打包的相对 `pi_assets` 路径。列出的路径不存在也会让构建失败。`pi_exclude` 会被直接拒绝：推导集合不能被裁剪，写它只会得到一个静默无效的过滤器。

可选 `[signing]` 给 release APK 签名。没有 `[signing]` 时 release 保持未签名；签名后要长期复用同一个 keystore，Android 拒绝用不同签名覆盖安装。keystore 和密码不要提交进仓库。

### 使用自己的资源配方

资源项目由打包者选择，不是 MaaTauriAndroid 的固定依赖。将配方放在自己的资源项目旁边，使用相对路径引用资源和 runtime ZIP；然后在 `local.properties` 中指定配方：

```properties
pi.profile=/path/to/your/pi-profile.toml
```

### 打包集合由推导得到，而不是显式列出

基础集合从来不会被列出。`PiPackage` 读取 `interface.json`，并跟随协议自身的引用：

| 来源 | 被打包内容 |
| --- | --- |
| `resource[].path`、`controller[].attach_resource_path` | 加载根目录（递归） |
| `import[]` | 任务/选项/预设文件，并继续读取以到达嵌套图标 |
| `languages{}` | 已声明的翻译文件 |
| 任意深度及每个导入文件中的 `icon` / `contact` / `license` / `description` / `doc` / `desc` / `welcome` | 当值指向文件时打包该文件；`$Key` 在每个已声明语言里查表，Markdown 图片链接和正文文件自身链接的目标都会一起打包 |
| `agent`（对象或数组） | 包含 `child_args` 入口点的 `agent` 目录 |
| `pretask`（对象或数组，含导入文件） | 项目内的 `exec` 和 `args` 文件路径；需要的同目录模块、配置等额外依赖通过 `pi_include` 补充 |
| — | `data/`，Agent 会读取它，但协议不会声明它 |

接口声明了、但项目中并不存在的路径会**使构建失败**。例如，资源目录改名后若忘记同步 `interface.json`，打包阶段会直接报缺失路径，不会等到安装后才发现加载失败。

被文档描述为“文件路径、URL 或纯文本”的值只在能解析为现有路径时才被当作路径处理，因此普通文字和远程 URL 会原样保留。绝对路径和 `..` 逃逸会被忽略。开发残留物（`__pycache__`、`.git`、`node_modules`、`.venv`、`*.pyc`/`*.pyo`）会在复制时被过滤掉。

## 资源约定

预任务在创建或连接 MaaFramework 控制器前按声明和导入顺序执行，工作目录是设备上包含 `interface.json` 的项目目录。设置页可勾选预任务并配置选项；不适用于当前控制器或资源的预任务不会执行。选项值以紧凑 JSON 追加为最后一个参数，只用于预任务，不参与 Pipeline 覆盖。任一预任务启动失败或退出码非零都会中止本次启动；停止运行或达到运行时限会结束正在执行的预任务。参数和进程输出可能包含密码，因此不会进入运行日志。

预任务使用应用身份和 Android 的进程环境，程序必须适用于 Android 且可执行。例如可用 `exec: "/system/bin/sh"` 配合 `args: ["./scripts/prepare.sh"]` 执行打包的脚本。桌面上的 `python`、`cmd.exe` 或桌面二进制不会自动映射到 Android 程序；Agent 的独立 Python runtime 也不会自动成为预任务解释器。Android 对应用可写目录中的二进制执行有限制，资源作者需要适配解释器或可执行程序的部署方式。

`input_type: "file"` / `"directory"` 使用系统选择器，本地共享存储中的选择保留原路径供特权 Agent 使用；目录不会复制到其他位置。没有可解析本地路径的文件在 Android 10 及以上通过 MediaStore 导入共享下载目录（最多 256 MiB）；云目录或其他没有本地路径的目录不能作为原生目录传给 MaaFramework。路径也可手动填写。选择路径不会给应用身份下的预任务额外授予文件系统权限，资源作者需按实际消费路径的进程身份确认访问权限。

Agent 和预任务收到的 `PI_INTERFACE_VERSION` 为 `v2.11.0`。Android 的 `PI_USER_DATA_DIR` 指向 `Context.getExternalFilesDir(null)` 下的 `user-data`，用于界面与 shell/root 子进程共享运行数据；外部存储不可用时省略此变量，不回退到 Agent 无法访问的内部私有目录。该路径保留 Android 返回的用户目录，不硬编码主用户存储路径。含密码的应用配置和 Keystore 仍由原有内部持久化流程管理。

按桌面端习惯写即可，下面几条是 Android 上会对不上的地方：

| 桌面端 | 在 MaaTauriAndroid 里 |
| --- | --- |
| 把资源放到工作目录旁 | 构建期打成 `assets/pi.zip`，设备上解包到应用私有存储，换资源重新出包 |
| `agent.child_exec` / `agent.child_args` 决定怎么起 agent | `child_args` 只参与打包，让 `agent/` 和入口文件进包；实际命令行由 profile 的 `exec` + `args` 决定 |
| 应用名、图标来自 PI 顶层 `label` / `icon` | 图标从 `interface.json` 的 `icon` 生成，应用名来自 profile 的 `app_name` |
| 改完资源刷新即可 | 资源随 APK 绑定，重装或清数据后生效；改 profile 也会改变打出的 APK |

`contact` / `license` 指向文件时，对应文件随 PI 打包，不需要在 profile 里另写条目。

## Android 推理后端

profile 的 `inference_backend` 在构建期固定，接受 `"onnx"`（默认）或 `"ncnn"`。ONNX 版包含 ONNX Runtime 和 FastDeploy OCR，NCNN 版包含 CPU 推理用的 NCNN。各资源 APK 的 MaaFramework 只包含选中的后端。Agent ZIP 是独立进程的依赖，Agent 自己使用的 Python ONNX Runtime 由其运行时配置决定。

无 profile 时也可通过 `MTA_INFERENCE_BACKEND=ncnn` 指定 NCNN 开发构建。CI 会验证 APK 中的原生库和 ELF 动态依赖。

### 模型文件要求

| 类别 | 必备文件 | 可选文件 |
| --- | --- | --- |
| OCR（`model/ocr/`） | `det.ncnn.param`、`det.ncnn.bin`、`rec.ncnn.param`、`rec.ncnn.bin`、`keys.txt` | `det.ncnn.json`、`rec.ncnn.json`（仅读取 `options`） |
| 识别模型（`model/detect/` 和 `model/classify/`） | `<stem>.ncnn.param`、`<stem>.ncnn.bin`、`<stem>.ncnn.json` | — |

`<stem>.ncnn.json` 必须为合法 JSON 对象，非 OCR 模型还必须提供固定 NCHW 且 batch 为 1 的 `input_shape`；若存在 `options`，可按模型配置 ARMv8.2+ FP16 开关（默认均为 `false` / fp32）：

```json
{
  "input_shape": [1, 3, 640, 640],
  "options": {
    "use_fp16_packed": true,
    "use_fp16_storage": true,
    "use_fp16_arithmetic": true
  }
}
```

开启 FP16 前需在目标设备上验证识别精度与兼容性（非 ARMv8.2 老设备不建议盲目开启）。

### 打包校验与日志排查

- ONNX 的默认 OCR 需要 `model/ocr/det.onnx`、`rec.onnx` 和 `keys.txt`。完整的自定义套件原样保留，自定义套件缺文件会报错。没有自定义 ONNX 模型时，资源准备脚本可从 MaaCommonAssets 复制整套默认模型。
- NCNN 打包先保留资源自带的完整 NCNN 模型，再在 Gradle 的暂存目录中转换只有 ONNX 的模型。转换范围是适用于 Android 的资源及控制器附加资源内的 `model/ocr`、`model/detect` 和 `model/classify`。命名 OCR 目录可只带识别模型，`keys.txt` 要与识别模型同目录。
- CI 使用 `scripts/requirements-ncnn.txt` 安装转换工具。MaaDeps v3.0.2 固定的 NCNN 源码版本是 `20260113`，对应使用此前发布的 PNNX `20260112`。检测和分类转换要求 ONNX 提供固定的单输入 NCHW 形状，并将模型元数据写入 `.ncnn.json`。
- Gradle 按所选后端校验资源和适用的 Android 控制器附加资源，然后在生成的 PI 目录中移除另一后端的 OCR 和识别模型。模型缺失或 NCNN 元数据不合法会中断打包。
- 运行日志会记录 `Using inference backend: NCNN (CPU) (triggered by Android build configuration)` 或 `Using inference backend: ONNXRuntime`。
- 首次选用 NCNN 时，MTA 会在常驻准备线程上注册 OpenMP 根线程，避免重建 Tasker 时触发静态链接的 OpenMP 运行时反复关闭和初始化。成功后应用日志会记录 `Pinned NCNN OpenMP runtime on mta-app-preparation`，同一准备线程只记录一次。若运行日志出现 `Failed to pin NCNN OpenMP runtime`，本轮会继续使用 NCNN，仍有原生崩溃风险。下次选用 NCNN 时会重试尚未成功的注册。

## Agent

资源的 `interface.json` 里声明了 `agent` 才需要这一节。没声明就把 TOML 里的 `agent` 整段删掉。

声明了却没配齐运行时，构建会直接失败，不会默默跳过。`interface.json` 的 `agent` 是对象时按 1 个算，是数组时有几个算几个；`[[agent.runtimes]]` 条数必须和它按顺序一一对应。

每个 runtime 是一个 ZIP：

- `bundle`：本地 runtime ZIP 路径，相对 profile 所在目录
- `exec`：ZIP 内的入口文件，相对 bundle 根，例如 `bin/python3`
- `executables`：ZIP 内需要显式标记成可执行的文件列表
- `args`：实际命令行参数
- `working_dir`：工作目录，通常写 `{pi}`
- `env`：可选，传给子进程的环境变量

`args`、`env` 和 `working_dir` 里可以用四个占位符：

- `{pi}`：解包后的 Project Interface 根目录
- `{bundle}`：runtime ZIP 解包后的根目录
- `{identifier}`：本次运行分给该 agent 的 TCP 端口
- `{nativeLib}`：应用原生库目录（`applicationInfo.nativeLibraryDir`）

`identifier` 不会像某些桌面端方案那样自动追加到命令最后；必须把 `{identifier}` 写进 `args`。子进程要实现 MaaFW 的 AgentServer 侧，监听这个端口，和壳内的 AgentClient 走 AgentClient/Server IPC。

Python 例子。`{abi}` 会在构建期替换成当前选择的 ABI（默认 `arm64-v8a`）：

```toml
[agent]
timeout_ms = 15000

[[agent.runtimes]]
bundle = "/absolute/path/to/agent-runtime.zip"
exec = "bin/python3"
executables = ["bin/python3"]
args = ["-u", "agent/main.py", "{identifier}"]
working_dir = "{pi}"

[agent.runtimes.env]
PYTHONHOME = "{bundle}/prefix"
PYTHONPATH = "{bundle}/site-packages/pure.zip:{bundle}/site-packages"
LD_LIBRARY_PATH = "{bundle}/prefix/lib:{bundle}/site-packages/chaquopy/lib:{bundle}/lib/{abi}:{nativeLib}"
MAAFW_BINARY_PATH = "{bundle}/lib/{abi}"
```

bundle ZIP 有硬性约束，任何语言的 agent 都躲不开：

- 不能包含符号链接
- 不能触发 ZIP64
- 必须包含 `lib/{abi}/libMaaAgentClient.so` 和 `lib/{abi}/libMaaAgentServer.so`

子进程真正需要的是 `libMaaAgentServer.so`，通过 `MAAFW_BINARY_PATH` 或 `LD_LIBRARY_PATH` 加载；`libMaaAgentClient.so` 只由应用宿主使用，但每个 bundle 仍必须携带它。

保持 `libMaaAgentClient.so` / `libMaaAgentServer.so` 的 MaaFramework 版本与 `vendor/maa/android` 中 vendored 的库一致。

### Python

用仓库脚本组运行时，不要自己拼一套 CPython。Python 内核来自 MaaAgentCoreAndroid 的预编译 core，本地只叠资源项目的依赖：

```bash
python3 scripts/build-agent-runtime.py \
  --project-dir resource/my_project \
  --out resource/my_project-agent-runtime-arm64-v8a.zip \
  --exclude pillow \
  --require pillow==11.0.0
```

这里的 `--exclude pillow` 跳过上游 Pillow 的安装项或版本约束，再由 `--require` 提供 Android 替代版本；不能据此认为项目不需要 Pillow。core 自带库的替换限制，以及尚未实现的按需组件选择，见 [Agent runtime 构建：替换语义与当前限制](agent-runtime.md#--exclude-的替换语义与当前限制)。

组装与打包都走仓库内的通用工具：`scripts/build_agent_bundle.py`（vendored 自 [MaaFwApp](https://github.com/Aliothmoon/MaaFwApp)，AGPL-3.0，来源 commit 见文件头，许可见 [../../scripts/MAA-FWAPP-LICENSE.md](../scripts/MAA-FWAPP-LICENSE.md)）组装 CPython + 标准库 + `maa` 包 + 资源项目的 `requirements.txt`，`src-tauri/profiles/pack_agent_bundle.py` 出 ZIP；`--core-repo` / `--core-tag` 由 runtime 脚本根据环境变量或默认值传入（默认 [Craun718/MaaAgentCoreAndroid](https://github.com/Craun718/MaaAgentCoreAndroid)）。

`src-tauri/profiles/pack_agent_bundle.py` 是构建 **Python** agent 压缩包的唯一受支持方式：

```bash
python3 src-tauri/profiles/pack_agent_bundle.py \
  <bundle_dir> <agent_lib_dir> <out_zip> [--abi arm64-v8a|x86_64]
```

它会解引用符号链接、强制非 ZIP64，把两个 `.so` 放进 `lib/<abi>/`，并且额外要求 MaaAgentCoreAndroid bundle 的 `agent-core.json` 标记。

> 注意：原生库版本由根目录 `.maafwversion` 声明（当前为 `v6.0.0`），通过 `MAAFW_VERSION` 传入构建；`MAAFW_CORE_REPO` 和 `MAAFW_CORE_TAG` 把 core 固定在 `agent-core-3.13.15-maafw6.0.0`，所以 bundle 里的 Python `maa` 包保持 `6.0.0`，core 自带副本会优先于 `requirements.txt` 中的 `maafw` 固定版本。Python agent 通过 AgentClient/Server IPC 与本机 agent 原生库通信，应使用同版客户端和服务端；MaaFW 6 的协议不能与 5.x 混用。

复用 ZIP 时，APK 构建会核对目标 ABI 与 Python core 清单中的 MaaFramework 版本；不匹配时请重建 ZIP。MTA 的编译型打包器会从标准原生库目录的版本标记写入独立清单，不需要 Python core。复用不带清单的旧编译型 ZIP 时，Gradle 会比对 ZIP 的两份 Agent 动态库。直接使用 Gradle 打包前，先用 `scripts/fetch-maafw.sh <ABI>` 准备官方参考库，也可重新打包 Agent ZIP 以生成版本清单。

### 编译型（C++ / Go / Rust）

运行时契约与语言无关。编译型 agent（单文件 ELF，或二进制加共享库）直接把自己的文件放进 ZIP，`exec` 指向 ZIP 内入口，`executables` 列出要标记可执行的文件：

```toml
[[agent.runtimes]]
bundle = "/absolute/path/to/compiled-agent-runtime.zip"
exec = "bin/my_agent"
executables = ["bin/my_agent"]
args = ["{identifier}"]
working_dir = "{pi}"

[agent.runtimes.env]
LD_LIBRARY_PATH = "{bundle}/lib/{abi}"
MAAFW_BINARY_PATH = "{bundle}/lib/{abi}"
```

这种 ZIP 不需要 `agent-core.json`。单文件 ELF 用 `scripts/pack_compiled_agent.py` 打包；手写 bundle 目录时才用普通 `zip`，但要自己保证无符号链接、不触发 ZIP64、带齐两个 `.so`。`agent.child_args` 要指向资源里的同一入口（编译型就写 ELF 路径），让入口随 PI 打包；实际拉起仍由 profile 的 `exec` 负责。进程通过 `{identifier}` 获得 TCP 端口，并且必须实现 AgentClient/Server IPC 协议。

## 出包

改完 profile 或上游资源后，重新跑构建即可：

```bash
cd src-tauri/gen/android
./gradlew :app:installDebug
./gradlew :app:assembleRelease
```

资源 APK 由 CI 先运行 `python3 scripts/build-resource.py <git-url> --ref <ref> --id <directory>`，其中会调用 `scripts/prepare-pi.py` 组装 PI，再执行 APK 构建。profile 改变会改变打包出的 APK；这是构建期嵌入，不是运行时开关。移除或清空 `pi.profile` 可回到 `src-tauri/fixtures/pi/minimal` 中的内置 fixture。

`scripts/setup.sh` 和 `src-tauri/profiles/pack_agent_bundle.py` 之外的细节见 [Agent runtime 构建](agent-runtime.md)。

## 装上之后

1. 安装资源项目提供的 APK。
2. 授权 Shizuku；root 设备可直接使用，应用内二选一。
3. 第一次打开会解包嵌入的 `pi.zip`；有 agent 时会一并解包 runtime。
4. 选服务器、核对任务、开始。

debug 构建每次的签名可能不同，覆盖安装报 `INSTALL_FAILED_UPDATE_INCOMPATIBLE` 时先卸载再装。

## 常见问题

| 现象 | 原因 |
| --- | --- |
| 构建报 `pi.profile points at a missing file` | profile 路径没写对，或文件不是 TOML |
| 构建报 `resource_id` 不合法 | 只允许小写字母、数字、下划线，且不能数字开头 |
| 构建报 agent 数量对不上 | `interface.json` 的 `agent[]` 和 `[[agent.runtimes]]` 没有按顺序一一对应 |
| 构建报 bundle 缺 `.so` | ZIP 里没有当前 ABI 对应的 `libMaaAgentClient.so` 和 `libMaaAgentServer.so` |
| 设备端拒绝解开 agent runtime | 包里有符号链接、触发了 ZIP64，或入口不是可执行文件 |

查看运行日志：

```bash
adb logcat -s MaaTauriAndroidControl
```
