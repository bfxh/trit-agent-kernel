#!/usr/bin/env bash
# 钩子链接线夹具：一份「装了但不串联」的护栏桩。
# 对应 2026-12-07 本机真实失效面：core.hooksPath 指到仓库外的全局护栏，护栏只跑自己的
# 身份检查就 exit 0，仓库那 8 步一次都没跑——文件在、名字对、读数漂亮，门却是死的。
# 它故意不认 TRIT_HOOK_PROBE，也不去找仓库钩子，所以 install-hooks.sh --check 必须判红。
echo "护栏桩：身份检查通过"
exit 0
