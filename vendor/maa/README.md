# Vendored MaaFramework

The `android/<ABI>` directories may contain unmodified official MaaFramework
runtime libraries downloaded by `scripts/fetch-maafw.sh` for Agent packaging.
Android APKs take their MaaFramework libraries from the single-backend
distribution produced by `scripts/build_maafw.py`. Both use the version in
the repository root's `.maafwversion`.

MaaFramework is distributed under the GNU Lesser General Public License version
3. See `MAA-LICENSE.md` for the license, the pinned upstream commit in
`scripts/build_maafw.py` for the corresponding source revision, and
`scripts/maafw/` for the NCNN-only source patch.

`libMaaAgentClient.so` is required for the Project Interface agent support: the
`MaaAgentClient*` entry points live in that library rather than in `libMaaFramework.so`,
and the Rust `maa-framework` bindings load it from the same directory as
`libMaaFramework.so` (see `CompositeLibrary` in `maa-framework-sys`). It must stay
next to `libMaaFramework.so` or `AgentClient` lookups fail at runtime.

`libMaaAgentServer.so` deliberately lives in the agent runtime bundle
(`resource/m9a-agent-runtime-arm64-v8a.zip`) instead, because only the Python agent
child process links against it; see `src-tauri/profiles/README.md`.
