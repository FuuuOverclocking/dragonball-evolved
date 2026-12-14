## iommufd 一直不支持 VFIO_UPDATE_VADDR, 后来补上了基于 memfd 的 IOMMU_IOAS_MAP_FILE + IOMMU_IOAS_CHANGE_PROCESS

背景: 热升级 + vfio 直通困难

1. 硬件正在 DMA, IOVA 翻译到 HPA, 映射表在硬件 IOMMU 页表
2. 热升级不能停 DMA, 不能动物理页
3. 矛盾: HVA 变了, 记账有问题

旧方案缺陷

老方案依赖 vfio type1 iommu 接口, VFIO_IOMMU_MAP_DMA 把传的 HVA pin 住, 再写 IOMMU 页表.
要热升级, 得打补丁 VFIO_UPDATE_VADDR, 不删 IOMMU 映射, 也不释放, 只是临时去掉 vaddr 记录.

新方案 iommufd 不做这个妥协

通过 fcntl(F_ADD_SEALS) 给 memfd 加上不可变限制, 防止乱改内存布局, 导致脱节.
IOMMU_IOAS_MAP_FILE 的设计解耦 DMA 映射与进程 vm. IOMMU_IOAS_CHANGE_PROCESS 原子移交进程所有权,
主要关于资源记账.

## VFIO_REGION_INFO_CAP_MSIX_MAPPABLE

MSI-X sub-page 有关