#!/usr/bin/env bash
#
# BlueKernel on Termux · 一键启动脚本
#
# ========= 用法 =========
# 1. 把本脚本 + 蓝内核构建产物（shell ELF）上传到 Termux 手机，
#    建议目录： ~/bluekernel/
# 2. Termux 里执行：
#       bash run-bluekernel.sh [kernel-elf-path]
#    不提供参数时默认查找同目录下的 ./shell
#
# ========= 内核 ELF 怎么 build =========
# RV64:
#   gn gen out/rv64.debug --args='board="qemu_riscv64" build_type="debug" qemu_vcpus=8'
#   ninja -C out/rv64.debug shell
#   → out/rv64.debug/bin/shell   (ELF 64-bit, RISC-V RV64)
#
# AArch64 (需要先把 CONFIG_NUM_CORES 从 8 调 8 已匹配板级，当前板级就是 8):
#   gn gen out/aarch64.debug --args='board="qemu_virt64_aarch64" build_type="debug"'
#   ninja -C out/aarch64.debug shell qemu_runner
#   → out/aarch64.debug/bin/shell
#   → out/aarch64.debug/user_app_fat.img   （AArch64 可选，内核 mount /fat 会用到）
#
# ========= 架构自动识别 =========
# 脚本会先 `file` 内核 ELF，自动匹配 qemu-system-riscv64 vs qemu-system-aarch64，
# 并套用 build/boards/*.gni 里的参数。

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KERNEL_ELF="${1:-${SCRIPT_DIR}/shell}"
: "${VCPUS:=8}"
: "${RAM_MB:=1024}"
# AArch64 会用到的 FAT 镜像（GN 构建时生成的 user_app_fat.img）
FAT_IMG="${2:-${SCRIPT_DIR}/user_app_fat.img}"

# ---------- 1. 校验 Termux 环境 ----------
if [[ ! -d "${PREFIX:-/data/data/com.termux/files/usr}" ]]; then
    echo "[!] 本脚本需要在 Termux 内运行（PREFIX 未设置）。" >&2
    exit 1
fi

echo "==> Termux prefix : ${PREFIX}"
echo "==> Kernel ELF    : ${KERNEL_ELF}"
echo "==> FAT image     : ${FAT_IMG} (AArch64 only)"

# ---------- 2. 装 QEMU ----------
ensure_qemu() {
    if command -v qemu-system-riscv64 >/dev/null 2>&1 && \
       command -v qemu-system-aarch64 >/dev/null 2>&1; then
        echo "==> QEMU 已安装: $(qemu-system-riscv64 --version | head -1)"
        return 0
    fi
    echo "==> 从 Termux main 安装 qemu-system-*-headless ..."
    pkg update -y
    pkg install -y \
        qemu-system-riscv64-headless \
        qemu-system-aarch64-headless \
        qemu-common qemu-utils
}

# ---------- 3. 识别内核架构并构造 QEMU 参数 ----------
# 输出两个全局变量：QEMU_BIN 和 QEMU_ARGS（数组）
resolve_arch() {
    if [[ ! -f "${KERNEL_ELF}" ]]; then
        echo "[!] 找不到内核 ELF: ${KERNEL_ELF}" >&2
        echo "    用法: bash run-bluekernel.sh <path/to/shell> [fat-img]" >&2
        exit 2
    fi

    local file_out
    file_out="$(file -b "${KERNEL_ELF}")"
    echo "==> ELF file output: ${file_out}"

    local qemu_bin
    local -a qemu_args

    case "${file_out}" in
        *"RISC-V"*|"RV64"*)
            echo "==> 识别为 RV64（匹配 build/boards/qemu_riscv64.gni）"
            qemu_bin="qemu-system-riscv64"
            # 板级 qemu_riscv64.gni: virt / -bios none / -smp
            # RV64 virtio 驱动在没有 FDT 时会 skip（boot.rs:130-136）；
            # QEMU virt 会自动给 FDT，所以正常走。
            qemu_args=(
                -M virt
                -bios none
                -smp "${VCPUS}"
                -m "${RAM_MB}"
                -kernel "${KERNEL_ELF}"
                -nographic
            )
            ;;

        *"AArch64"*|*"ARM aarch64"*|"ELF 64-bit LSB pie executable, ARM")
            echo "==> 识别为 AArch64（匹配 build/boards/qemu_virt64_aarch64.gni）"
            qemu_bin="qemu-system-aarch64"
            # 板级 qemu_virt64_aarch64.gni: virt + virtualization=on,gic-version=3
            # + -cpu cortex-a53 + stdio mux chardev + virtio-rng
            qemu_args=(
                -M virt,virtualization=on,gic-version=3
                -cpu cortex-a53
                -smp "${VCPUS}"
                -m "${RAM_MB}"
                -chardev stdio,id=con,mux=on
                -serial chardev:con
                -global virtio-mmio.force-legacy=false
                -device virtio-rng-device,bus=virtio-mmio-bus.1
                -mon chardev=con,mode=readline
            )
            # 可选 FAT 镜像：蓝内核 aarch64 会 mount /fat，
            # 里面必须有 exec_app.elf（由 GN 的 gen_fat_image 生成）。
            if [[ -f "${FAT_IMG}" ]]; then
                echo "==> 附加 FAT 块设备 (virtio-blk) ${FAT_IMG}"
                qemu_args+=(
                    -drive "file=${FAT_IMG},if=none,format=raw,id=hd"
                    -device "virtio-blk-device,bus=virtio-mmio-bus.3,drive=hd"
                )
            else
                echo "  · 未提供 user_app_fat.img，内核 mount /fat 会失败。" \
                     "纯 shell 验证 OK，但 full boot 需要 GN 构建 qemu_runner 目标。"
            fi
            qemu_args+=(
                -kernel "${KERNEL_ELF}"
                -nographic
            )
            ;;

        *)
            echo "[!] 无法识别 ELF 架构：${file_out}" >&2
            exit 3
            ;;
    esac

    QEMU_BIN="${qemu_bin}"
    QEMU_ARGS=("${qemu_args[@]}")
}

# ---------- 4. 启动 ----------
ensure_qemu
resolve_arch

echo
echo "========== BlueKernel QEMU Launcher (Termux) =========="
echo "  qemu   : ${QEMU_BIN}"
echo "  args   : ${QEMU_ARGS[*]}"
echo "========================================================"
echo

exec "${QEMU_BIN}" "${QEMU_ARGS[@]}"
