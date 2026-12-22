#!/bin/bash
# 在工作区根目录下准备只读参考资料：
# .references/{firecracker,cloud-hypervisor,crosvm,qemu,linux,specs/,specs-pdf-to-txt/,rustguide.md}。
# 已存在的条目跳过；要刷新某项，删除对应目录或文件后重跑。

set -uo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
refs=$root/.references
failed=()

# 先写入 <dest>.partial，成功后再改名，中断的下载不会在重跑时被当作已完成。
run() {
    local step=$1 name=$2
    local dest=$refs/$name
    if [[ -e $dest ]]; then
        echo "skip $name: already exists"
        return
    fi
    echo "==> $name"
    rm -rf "$dest.partial"
    mkdir -p "${dest%/*}"
    if "$step" "$dest.partial" "${@:3}" && mv "$dest.partial" "$dest"; then
        return
    fi
    rm -rf "$dest.partial"
    failed+=("$name")
}

clone() {
    local dest=$1 url=$2 ref=${3:-}
    git clone --depth 1 ${ref:+--branch "$ref"} "$url" "$dest"
}

download() {
    local dest=$1 url=$2
    curl --fail --location --retry 3 --proto '=https' --output "$dest" "$url"
}

unpack() {
    local dest=$1 url=$2 archive status
    archive=$(mktemp) || return
    download "$archive" "$url" && unzip -q "$archive" -d "$dest"
    status=$?
    rm -f "$archive"
    return $status
}

# 把单个 PDF 抽成同名 .txt, 逐行前缀 p<页号>: grep 命中即得页码,
# 再用 pdftotext -layout -f N -l N 读该页原文. 页号即 PDF 物理页.
# ACPI、UEFI、virtio 请优先查 specs/ 下的 .rst/.tex 源码, 章节结构和交叉引用都在,
# 比转出来的文本更准.
extract_pdf_txt() {
    local dest=$1 pdf=$2
    pdftotext -layout "$pdf" - |
        awk -v RS='\f' '{n=split($0,L,"\n"); for(i=1;i<=n;i++) print "p" NR "\t" L[i]}' \
        >"$dest"
}

sync_pdf_to_txt() {
    if ! command -v pdftotext >/dev/null; then
        echo "pdftotext not found: install poppler-utils" >&2
        failed+=("specs-pdf-to-txt")
        return
    fi
    local pdf count=0
    while IFS= read -r pdf; do
        run extract_pdf_txt "specs-pdf-to-txt/$(basename "$pdf" .pdf).txt" "$pdf"
        count=$((count + 1))
    done < <(find "$refs/specs" -name '*.pdf' | sort)
    if ((!count)); then
        failed+=("specs-pdf-to-txt")
    fi
}

run clone firecracker https://github.com/firecracker-microvm/firecracker.git
run clone cloud-hypervisor https://github.com/cloud-hypervisor/cloud-hypervisor.git
run clone crosvm https://github.com/google/crosvm.git
run clone qemu https://gitlab.com/qemu-project/qemu.git
run clone linux https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git

# Google Rust 风格指南, 取 gh-pages 分支上的 Markdown 源。
run download rustguide.md https://raw.githubusercontent.com/google/styleguide/refs/heads/gh-pages/rustguide.md

# zip 内含 PDF、HTML 与 TeX 源码。
run unpack specs/virtio-1.4 https://docs.oasis-open.org/virtio/virtio/v1.4/cs01/virtio-v1.4-cs01.zip
# uefi.org 有 Cloudflare 质询，脚本无法下载；改用 UEFI Forum 发布的 reStructuredText 源码。
run clone specs/acpi-6.5 https://github.com/UEFI/ACPI-Specification-Release.git ACPI_6.5
run clone specs/uefi-2.11 https://github.com/UEFI/UEFI-Specification-Release.git UEFI_2.11
# Intel 的固定链接，总是指向最新的合订本。
run download specs/intel-sdm.pdf https://cdrdv2.intel.com/v1/dl/getContent/671200
# Intel 官网已下线，使用 MIT 6.828 的镜像。
run download specs/intel-mp-1.4.pdf https://pdos.csail.mit.edu/6.828/2018/readings/ia32/MPspec.pdf
# docs.amd.com 的 documentId 绑定修订版 (此为 24593 Rev 3.46)；新版可用
# POST https://docs.amd.com/api/khub/documents/search '{"query":"24593"}' 查到。
run download specs/amd-apm-vol2.pdf https://docs.amd.com/api/khub/documents/LNBl5evreogi0r25VIFF2g/content

# ARM64 规范: documentation-service.arm.com 的 static ID 绑定具体修订版;
# 新版可查 https://documentation-service.arm.com/documentation/<doc_id>/latest 的 _links.resources.
# Arm Architecture Reference Manual for A-profile (DDI 0487 N.a, EAC).
run download specs/arm-arm-a-profile.pdf https://documentation-service.arm.com/static/6b23e30a104f53664ed8b38b
# Arm GICv3 and GICv4 Architecture Specification (IHI 0069 H.c, EAC).
run download specs/arm-gic-v3-v4.pdf https://documentation-service.arm.com/static/6b21a2f9a1e90e2fe4c5472a
# Arm SMMUv3 Architecture Specification (IHI 0070 H.a, EAC).
run download specs/arm-smmu-v3.pdf https://documentation-service.arm.com/static/6af19af08dd1453dd1a3c5d2
# Arm IO Remapping Table (IORT) Platform Design Document (DEN 0049 E.f, REL).
run download specs/arm-iort.pdf https://documentation-service.arm.com/static/664381bb38084307512b9c43
# Arm Base System Architecture 1.3 (DEN 0094 F, EAC).
run download specs/arm-bsa.pdf https://documentation-service.arm.com/static/6b17dbe23c59a124795fbce0
# Arm Server Base System Architecture 8.0 (DEN 0029 J, EAC).
run download specs/arm-sbsa.pdf https://documentation-service.arm.com/static/68c934bd8a337a2bc66460b3
# Arm Base Boot Requirements 2.2 (DEN 0044 I, REL).
run download specs/arm-bbr.pdf https://documentation-service.arm.com/static/68512137d12d1a1df64f239d
# Arm Power State Coordination Interface (DEN 0022 F.b, REL).
run download specs/arm-psci.pdf https://documentation-service.arm.com/static/6703a8b8d7e4b739d817e10d
# Arm SMC Calling Convention 1.7 (DEN 0028 H, EAC1).
run download specs/arm-smccc.pdf https://documentation-service.arm.com/static/6afac7a1fc9a171e629eba1f
# Arm Paravirtualized Time for Arm-based Systems 1.0 (DEN 0057 A.b, REL).
run download specs/arm-pv-time.pdf https://documentation-service.arm.com/static/62a71a4cb334256d9ea8b4fd
# Arm PrimeCell UART (PL011) TRM (DDI 0183 G, r1p5).
run download specs/arm-pl011-uart.pdf https://documentation-service.arm.com/static/5e8e36c2fd977155116a90b5
# Arm PrimeCell Real Time Clock (PL031) TRM (DDI 0224 C, r1p3).
run download specs/arm-pl031-rtc.pdf https://documentation-service.arm.com/static/5fa13c81b1a7c5445f29021e
# Arm PrimeCell GPIO (PL061) TRM (DDI 0190, r1p0).
run download specs/arm-pl061-gpio.pdf https://documentation-service.arm.com/static/5e8e38e9fd977155116a9267
# Devicetree Specification v0.4 (direct Linux kernel boot FDT).
run download specs/devicetree-0.4.pdf https://github.com/devicetree-org/devicetree-specification/releases/download/v0.4/devicetree-specification-v0.4.pdf

# 依赖上面的 PDF (以及手动放入 specs/ 的 PCIe 规范), 必须最后执行.
sync_pdf_to_txt

if ((${#failed[@]})); then
    echo "failed: ${failed[*]}" >&2
    exit 1
fi
echo "references ready: $refs"
