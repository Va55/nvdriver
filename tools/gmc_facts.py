#!/usr/bin/env python3
"""Compiler-exact facts of a GMCAPI-generation release (615.71.09 and later), for its driver profile.

The kernel-side RM in NVIDIA's open kernel modules at a release's tag is the code that talks to that release's
`gsp_ga10x.bin`, so its headers are the reference for the transport (MCTP/NVDM queue elements), the GMCAPI boot
handshake, `GSP_ARGUMENTS_CACHED`, `GspLoadExecHsBinaryParams` and the RM blocks the kernel side fills. This module

  1. derives the include paths and defines from the tree's own `src/nvidia/Makefile`,
  2. compiles a probe with the same include prelude as `src/kernel/gpu/gsp/message_queue_cpu.c`,
  3. returns every size, offset and constant nvdriver relies on (`collect`), the values read from function bodies
     and registry defaults (`profile_values`) and the build identity (`identity`), and
  4. checks the invariants: the values the GMCAPI code in nvdriver keeps as constants because the procedure is
     written against them (`INVARIANTS`; a change there needs code, not only a new profile).

`tools/driver_profile.py` turns the result into a profile (`src/nvidia/src/profile/v<release>.rs`).

Usage:
    python3 tools/gmc_facts.py --root DIR [--emit]   # invariants check, or all facts and profile values as JSON
    (env OPEN_GPU_ROOT instead of --root)

Exit status 0 = every invariant holds; 1 = an invariant differs (listed); 2 = no tree.
"""
import argparse
import ast
import json
import operator
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import tempfile

COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def _run_bounded(cmd, *, timeout, cwd=None):
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
    except BaseException:
        try:
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.communicate(timeout=5)
            except (subprocess.TimeoutExpired, ValueError):
                pass
        finally:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    stream.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        raise
    return subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)

# key -> C expression (evaluated as unsigned long long in the probe)
FACTS = {
    # message queue element (message_queue_priv.h): MCTP/NVDM framing, no checksum
    "elem.sizeof": "sizeof(GSP_MSG_QUEUE_ELEMENT)",
    "elem.mctpMagic": "offsetof(GSP_MSG_QUEUE_ELEMENT, mctpMagic)",
    "elem.mctpPayloadSize": "offsetof(GSP_MSG_QUEUE_ELEMENT, mctpPayloadSize)",
    "elem.mctpHeader": "offsetof(GSP_MSG_QUEUE_ELEMENT, mctpHeader)",
    "elem.nvdmHeader": "offsetof(GSP_MSG_QUEUE_ELEMENT, nvdmHeader)",
    "elem.noEncryption.nvdmPayloadSize": "offsetof(GSP_MSG_QUEUE_ELEMENT, noEncryption.nvdmPayloadSize)",
    "elem.noEncryption.payload": "offsetof(GSP_MSG_QUEUE_ELEMENT, noEncryption.payload)",
    "elem.withEncryption.payload": "offsetof(GSP_MSG_QUEUE_ELEMENT, withEncryption.payload)",
    "elem.SIZE_NO_ENCRYPTION": "GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION",
    "elem.SIZE_WITH_ENCRYPTION": "GSP_MSG_QUEUE_ELEMENT_SIZE_WITH_ENCRYPTION",
    "elem.ENCRYPTION_OFFSET": "GSP_MSG_QUEUE_ELEMENT_ENCRYPTION_OFFSET",
    "MCTP_MAGIC": "MCTP_MAGIC",
    "MCTP_MAGIC_SEEN": "MCTP_MAGIC_SEEN",
    "mctp.transport_som_eom": "mctpCreateTransportHeader(1, 1, 0, 0, 0)",
    "mctp.nvdm_rm_rpc": "mctpCreateNvdmHeader(NVDM_TYPE_RM_RPC)",
    "mctp.nvdm_gmcapi": "mctpCreateNvdmHeader(NVDM_TYPE_GMCAPI)",
    "NVDM_TYPE_RM_RPC": "NVDM_TYPE_RM_RPC",
    "NVDM_TYPE_GMCAPI": "NVDM_TYPE_GMCAPI",
    # vGPU-style RPC header carried as the NVDM payload
    "rpc.sizeof": "sizeof(rpc_message_header_v)",
    "rpc.function": "offsetof(rpc_message_header_v, function)",
    "rpc.length": "offsetof(rpc_message_header_v, length)",
    "rpc.rpc_result": "offsetof(rpc_message_header_v, rpc_result)",
    "rpc.sequence": "offsetof(rpc_message_header_v, sequence)",
    # queue headers (msgq_priv.h)
    "msgqTx.sizeof": "sizeof(msgqTxHeader)",
    "msgqTx.entryOff": "offsetof(msgqTxHeader, entryOff)",
    # GMCAPI (gmcapi_base.h, gmcapi_table.h)
    "gmcapi.sizeof": "sizeof(GMCAPI_HEADER)",
    "gmcapi.command": "offsetof(GMCAPI_HEADER, command)",
    "gmcapi.size": "offsetof(GMCAPI_HEADER, size)",
    "gmcapi.sequence": "offsetof(GMCAPI_HEADER, sequence)",
    "gmcapi.status": "offsetof(GMCAPI_HEADER, response.status)",
    "gmcapi.data": "offsetof(GMCAPI_HEADER, data)",
    "GMCAPI_HEADER_COMMAND_ID_MASK": "GMCAPI_HEADER_COMMAND_ID_MASK",
    "GMCAPI_CMD_GSP_INIT": "GMCAPI_CMD_GSP_INIT",
    "GMCAPI_CMD_EXEC_GENERIC_BOOTLOADER": "GMCAPI_CMD_EXEC_GENERIC_BOOTLOADER",
    "GMCAPI_CMD_EXEC_HS_BINARY": "GMCAPI_CMD_EXEC_HS_BINARY",
    "GMCAPI_CMD_GSP_SUSPEND": "GMCAPI_CMD_GSP_SUSPEND",
    "GMCAPI_CMD_GSP_RESUME_DONE": "GMCAPI_CMD_GSP_RESUME_DONE",
    # RPC function / event numbers the GA10x path uses (rpc_global_enums.h)
    "fn.FREE": "NV_VGPU_MSG_FUNCTION_FREE",
    "fn.UNLOADING_GUEST_DRIVER": "NV_VGPU_MSG_FUNCTION_UNLOADING_GUEST_DRIVER",
    "fn.GET_GSP_STATIC_INFO": "NV_VGPU_MSG_FUNCTION_GET_GSP_STATIC_INFO",
    "fn.GSP_SET_SYSTEM_INFO": "NV_VGPU_MSG_FUNCTION_GSP_SET_SYSTEM_INFO",
    "fn.SET_REGISTRY": "NV_VGPU_MSG_FUNCTION_SET_REGISTRY",
    "fn.GSP_RM_CONTROL": "NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL",
    "fn.GSP_RM_ALLOC": "NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC",
    "ev.GSP_INIT_DONE": "NV_VGPU_MSG_EVENT_GSP_INIT_DONE",
    "ev.GSP_RUN_CPU_SEQUENCER": "NV_VGPU_MSG_EVENT_GSP_RUN_CPU_SEQUENCER",
    "ev.POST_EVENT": "NV_VGPU_MSG_EVENT_POST_EVENT",
    "ev.RC_TRIGGERED": "NV_VGPU_MSG_EVENT_RC_TRIGGERED",
    "ev.MMU_FAULT_QUEUED": "NV_VGPU_MSG_EVENT_MMU_FAULT_QUEUED",
    "ev.OS_ERROR_LOG": "NV_VGPU_MSG_EVENT_OS_ERROR_LOG",
    "ev.UCODE_LIBOS_PRINT": "NV_VGPU_MSG_EVENT_UCODE_LIBOS_PRINT",
    "ev.PERF_BRIDGELESS_INFO_UPDATE": "NV_VGPU_MSG_EVENT_PERF_BRIDGELESS_INFO_UPDATE",
    "ev.GSP_LOCKDOWN_NOTICE": "NV_VGPU_MSG_EVENT_GSP_LOCKDOWN_NOTICE",
    "ev.GSP_POST_NOCAT_RECORD": "NV_VGPU_MSG_EVENT_GSP_POST_NOCAT_RECORD",
    # GSP_ARGUMENTS_CACHED (gsp_init_args.h)
    "args.sizeof": "sizeof(GSP_ARGUMENTS_CACHED)",
    "args.magic": "offsetof(GSP_ARGUMENTS_CACHED, magic)",
    "args.size": "offsetof(GSP_ARGUMENTS_CACHED, size)",
    "args.flags": "offsetof(GSP_ARGUMENTS_CACHED, flags)",
    "args.mq.flags": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.flags)",
    "args.mq.sharedMemPhysAddr": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.sharedMemPhysAddr)",
    "args.mq.pageTableEntryCount": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.pageTableEntryCount)",
    "args.mq.cmdQueueOffset": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.cmdQueueOffset)",
    "args.mq.statQueueOffset": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.statQueueOffset)",
    "args.mq.queueElementHdrSize": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.queueElementHdrSize)",
    "args.mq.queueElementSizeMin": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.queueElementSizeMin)",
    "args.mq.queueElementSizeMax": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.queueElementSizeMax)",
    "args.mq.queueHeaderAlign": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.queueHeaderAlign)",
    "args.mq.queueElementAlign": "offsetof(GSP_ARGUMENTS_CACHED, messageQueueInitArguments.queueElementAlign)",
    "args.srInitArguments": "offsetof(GSP_ARGUMENTS_CACHED, srInitArguments)",
    "args.gpuInstance": "offsetof(GSP_ARGUMENTS_CACHED, gpuInstance)",
    "args.profilerArgs": "offsetof(GSP_ARGUMENTS_CACHED, profilerArgs)",
    "args.sysmemHeapArgs": "offsetof(GSP_ARGUMENTS_CACHED, sysmemHeapArgs)",
    "args.rmStateMonitorBufferArgs": "offsetof(GSP_ARGUMENTS_CACHED, rmStateMonitorBufferArgs)",
    "args.bindataArgs": "offsetof(GSP_ARGUMENTS_CACHED, bindataArgs)",
    "args.vbiosOverrideArgs": "offsetof(GSP_ARGUMENTS_CACHED, vbiosOverrideArgs)",
    # ctxswDumpArgs follows vbiosOverrideArgs in the releases that have it (620 and later). The member is not in 615,
    # where `offsetof` would not compile; this is where it starts, and a release without it has
    # `args.ctxswDumpArgs + 16 > args.sizeof` (`tools/bootdump_diff.py` tests exactly that).
    "args.ctxswDumpArgs": "offsetof(GSP_ARGUMENTS_CACHED, vbiosOverrideArgs) + sizeof(((GSP_ARGUMENTS_CACHED *)0)->vbiosOverrideArgs)",
    "GSP_ARGUMENTS_MAGIC_VALUE": "GSP_ARGUMENTS_MAGIC_VALUE",
    "GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION": "GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION",
    "GSP_ARGUMENTS_FLAG_STACK_IN_DMEM": "GSP_ARGUMENTS_FLAG_STACK_IN_DMEM",
    "MESSAGE_QUEUE_INIT_FLAG_ENCRYPTION": "MESSAGE_QUEUE_INIT_FLAG_ENCRYPTION",
    "RM_PAGE_SIZE": "RM_PAGE_SIZE",
    "RM_PAGE_SHIFT": "RM_PAGE_SHIFT",
    # GspFwWprMeta (gsp_fw_wpr_meta.h)
    "wpr.sizeof": "sizeof(GspFwWprMeta)",
    "wpr.revision": "offsetof(GspFwWprMeta, revision)",
    "wpr.pagingConfig": "offsetof(GspFwWprMeta, pagingConfig)",
    "wpr.flags": "offsetof(GspFwWprMeta, flags)",
    "GSP_FW_WPR_META_REVISION": "GSP_FW_WPR_META_REVISION",
    # GSP_FMC_BOOT_PARAMS (gspifpub.h). gspTdispParams is 620+ only (OPTIONAL_FACTS); without it
    # profile_values stores layout.fmc.bytes = 0 for a non-R620-shaped layout.
    "fmc.sizeof": "sizeof(GSP_FMC_BOOT_PARAMS)",
    "fmc.bootGspRmParams": "offsetof(GSP_FMC_BOOT_PARAMS, bootGspRmParams)",
    "fmc.gspRmParams": "offsetof(GSP_FMC_BOOT_PARAMS, gspRmParams)",
    "fmc.gspRmMemParams": "offsetof(GSP_FMC_BOOT_PARAMS, gspRmMemParams)",
    "fmc.gspTdispParams": "offsetof(GSP_FMC_BOOT_PARAMS, gspTdispParams)",
    # GSP-RM WPR heap sizing (gsp_fw_heap.h / _kgspCalculateFwHeapSize)
    "heap.OS_SIZE_LIBOS2": "GSP_FW_HEAP_PARAM_OS_SIZE_LIBOS2",
    "heap.OS_SIZE_LIBOS3_BAREMETAL": "GSP_FW_HEAP_PARAM_OS_SIZE_LIBOS3_BAREMETAL",
    "heap.BASE_RM_SIZE_TU10X": "GSP_FW_HEAP_PARAM_BASE_RM_SIZE_TU10X",
    "heap.BASE_RM_SIZE_GH100": "GSP_FW_HEAP_PARAM_BASE_RM_SIZE_GH100",
    "heap.SIZE_PER_GB": "GSP_FW_HEAP_PARAM_SIZE_PER_GB",
    "heap.CLIENT_ALLOC_SIZE": "GSP_FW_HEAP_PARAM_CLIENT_ALLOC_SIZE",
    "heap.LIBOS2_MIN_MB": "GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS2_MIN_MB",
    "heap.LIBOS2_MAX_MB": "GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS2_MAX_MB",
    "heap.LIBOS3_BAREMETAL_MIN_MB": "GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS3_BAREMETAL_MIN_MB",
    "heap.LIBOS3_BAREMETAL_MAX_MB": "GSP_FW_HEAP_SIZE_OVERRIDE_LIBOS3_BAREMETAL_MAX_MB",
    # GspStaticConfigInfo (gsp_static_config.h): the fields the GA10x path reads
    "static.sizeof": "sizeof(GspStaticConfigInfo)",
    "static.gidInfo": "offsetof(GspStaticConfigInfo, gidInfo)",
    "static.fbRegionInfoParams": "offsetof(GspStaticConfigInfo, fbRegionInfoParams)",
    "static.fbRegion0": "offsetof(GspStaticConfigInfo, fbRegionInfoParams.fbRegion)",
    "static.fbRegionStride": "sizeof(((GspStaticConfigInfo *)0)->fbRegionInfoParams.fbRegion[0])",
    "static.engineCaps": "offsetof(GspStaticConfigInfo, engineCaps)",
    "static.fb_length": "offsetof(GspStaticConfigInfo, fb_length)",
    "static.bar1PdeBase": "offsetof(GspStaticConfigInfo, bar1PdeBase)",
    "static.bar2PdeBase": "offsetof(GspStaticConfigInfo, bar2PdeBase)",
    "static.bSplitVasBetweenServerClientRm": "offsetof(GspStaticConfigInfo, bSplitVasBetweenServerClientRm)",
    "static.hInternalClient": "offsetof(GspStaticConfigInfo, hInternalClient)",
    "static.hInternalDevice": "offsetof(GspStaticConfigInfo, hInternalDevice)",
    "static.hInternalSubdevice": "offsetof(GspStaticConfigInfo, hInternalSubdevice)",
    # GMCAPI over the RM queue (gmcapi_base.h, gmcapi_table.h, nvstatuscodes.h, message_queue_priv.h)
    "maxRpcSize": "gspMsgQueueGetMaxRpcSize(RM_PAGE_SIZE * 16, GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION)",
    "GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE": "GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE",
    "GMCAPI_FLAGS_FIRE_AND_FORGET": "GMCAPI_FLAGS_FIRE_AND_FORGET",
    "NV_ERR_GMCAPI_INVALID_COMMAND_ID": "NV_ERR_GMCAPI_INVALID_COMMAND_ID",
    "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_LARGE": "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_LARGE",
    "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_SMALL": "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_SMALL",
    "NV_ERR_GMCAPI_MAX_RESPONSE_SIZE_TOO_SMALL": "NV_ERR_GMCAPI_MAX_RESPONSE_SIZE_TOO_SMALL",
    "NV_ERR_GMCAPI_INTERNAL_RM_ERROR": "NV_ERR_GMCAPI_INTERNAL_RM_ERROR",
    # GspLoadExecHsBinaryParams (rmgspseq.h), the request of GMCAPI EXEC_HS_BINARY
    "hs.sizeof": "sizeof(GspLoadExecHsBinaryParams)",
    "hs.imemPhysAddr": "offsetof(GspLoadExecHsBinaryParams, imemPhysAddr)",
    "hs.dmemPhysAddr": "offsetof(GspLoadExecHsBinaryParams, dmemPhysAddr)",
    "hs.ucodeImemVA": "offsetof(GspLoadExecHsBinaryParams, ucodeImemVA)",
    "hs.ucodeImemPA": "offsetof(GspLoadExecHsBinaryParams, ucodeImemPA)",
    "hs.ucodeImemSize": "offsetof(GspLoadExecHsBinaryParams, ucodeImemSize)",
    "hs.ucodeDmemVA": "offsetof(GspLoadExecHsBinaryParams, ucodeDmemVA)",
    "hs.ucodeDmemPA": "offsetof(GspLoadExecHsBinaryParams, ucodeDmemPA)",
    "hs.ucodeDmemSize": "offsetof(GspLoadExecHsBinaryParams, ucodeDmemSize)",
    "hs.hsSigDmemAddr": "offsetof(GspLoadExecHsBinaryParams, hsSigDmemAddr)",
    "hs.engineIdMask": "offsetof(GspLoadExecHsBinaryParams, engineIdMask)",
    "hs.ucodeId": "offsetof(GspLoadExecHsBinaryParams, ucodeId)",
    # GspLoadExecGenericBootloaderParams (rmgspseq.h), the request of GMCAPI EXEC_GENERIC_BOOTLOADER (Turing)
    "genbl.sizeof": "sizeof(GspLoadExecGenericBootloaderParams)",
    "genbl.dmemDesc": "offsetof(GspLoadExecGenericBootloaderParams, dmemDesc)",
    "genbl.dmemDescSize": "offsetof(GspLoadExecGenericBootloaderParams, dmemDescSize)",
    "genbl.addrSpace": "offsetof(GspLoadExecGenericBootloaderParams, addrSpace)",
    "genbl.cpuCacheAttrib": "offsetof(GspLoadExecGenericBootloaderParams, cpuCacheAttrib)",
    "bldesc.sizeof": "sizeof(RM_FLCN_BL_DMEM_DESC)",
    "bldesc.ctxDma": "offsetof(RM_FLCN_BL_DMEM_DESC, ctxDma)",
    "ADDR_SYSMEM": "ADDR_SYSMEM", "ADDR_FBMEM": "ADDR_FBMEM",
    "NV_MEMORY_CACHED": "NV_MEMORY_CACHED", "NV_MEMORY_UNCACHED": "NV_MEMORY_UNCACHED",
    # kernel-side RM controls whose layout changed since 580.178.04 (tools/diff_rm_layouts.py)
    "kgr_get_info.sizeof": "sizeof(NV2080_CTRL_INTERNAL_STATIC_KGR_GET_INFO_PARAMS)",
    "NV0080_CTRL_GR_INFO_INDEX_MAX_SUBCONTEXT_COUNT": "NV0080_CTRL_GR_INFO_INDEX_MAX_SUBCONTEXT_COUNT",
    "devinfo.sizeof": "sizeof(NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS)",
    "devinfo.entries": "offsetof(NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS, entries)",
    "devinfo.entry.sizeof": "sizeof(NV2080_CTRL_FIFO_DEVICE_ENTRY)",
    "ENGINE_INFO_TYPE_RM_ENGINE_TYPE": "ENGINE_INFO_TYPE_RM_ENGINE_TYPE",
    "ENGINE_INFO_TYPE_RUNLIST": "ENGINE_INFO_TYPE_RUNLIST",
    # GR_GET_INFO (v1, list behind a user pointer) answered through GR_GET_INFO_V2 (inline list)
    "gr_info_v2.sizeof": "sizeof(NV2080_CTRL_GR_GET_INFO_V2_PARAMS)",
    "gr_info_v2.grRouteInfo": "offsetof(NV2080_CTRL_GR_GET_INFO_V2_PARAMS, grRouteInfo)",
    "NV2080_CTRL_GR_INFO_MAX_SIZE": "NV2080_CTRL_GR_INFO_MAX_SIZE",
    # GPU_GET_INFO (v1, list behind a user pointer): the longest list
    "NV2080_CTRL_GPU_INFO_MAX_LIST_SIZE": "NV2080_CTRL_GPU_INFO_MAX_LIST_SIZE",
    # allocation blocks the kernel side fills for GSP-RM (alloc/alloc_channel.h, cla06c.h)
    "tsg.sizeof": "sizeof(NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS)",
    "chan.sizeof": "sizeof(NV_CHANNEL_ALLOC_PARAMS)",
    "chan.hObjectEccError.end": "offsetof(NV_CHANNEL_ALLOC_PARAMS, hObjectEccError) + 4",
    "chan.hUserdMemory": "offsetof(NV_CHANNEL_ALLOC_PARAMS, hUserdMemory)",
    "chan.userdOffset": "offsetof(NV_CHANNEL_ALLOC_PARAMS, userdOffset)",
    "chan.engineType": "offsetof(NV_CHANNEL_ALLOC_PARAMS, engineType)",
    "chan.cid": "offsetof(NV_CHANNEL_ALLOC_PARAMS, cid)",
    "chan.subDeviceId": "offsetof(NV_CHANNEL_ALLOC_PARAMS, subDeviceId)",
    "chan.instanceMem": "offsetof(NV_CHANNEL_ALLOC_PARAMS, instanceMem)",
    "chan.userdMem": "offsetof(NV_CHANNEL_ALLOC_PARAMS, userdMem)",
    "chan.ramfcMem": "offsetof(NV_CHANNEL_ALLOC_PARAMS, ramfcMem)",
    "chan.mthdbufMem": "offsetof(NV_CHANNEL_ALLOC_PARAMS, mthdbufMem)",
    "chan.hPhysChannelGroup": "offsetof(NV_CHANNEL_ALLOC_PARAMS, hPhysChannelGroup)",
    "chan.internalFlags": "offsetof(NV_CHANNEL_ALLOC_PARAMS, internalFlags)",
    "chan.errorNotifierMem": "offsetof(NV_CHANNEL_ALLOC_PARAMS, errorNotifierMem)",
    "chan.ProcessID": "offsetof(NV_CHANNEL_ALLOC_PARAMS, ProcessID)",
    "chan.flags": "offsetof(NV_CHANNEL_ALLOC_PARAMS, flags)",
    "chan.hVASpace": "offsetof(NV_CHANNEL_ALLOC_PARAMS, hVASpace)",
    "chan.gpFifoEntries": "offsetof(NV_CHANNEL_ALLOC_PARAMS, gpFifoEntries)",
    # RM_USER_SHARED_DATA (cl00de.h, ctrl2080internal.h, ctrl2080gpu.h, nvrm_registry.h)
    "rusd.sizeof": "sizeof(NV00DE_SHARED_DATA)",
    # the polled sections nvdriver's hwmon reads (RusdReadData: the section's lastModifiedTimestamp, then the whole
    # section, then the timestamp again; each section starts with its timestamp, checked as an invariant)
    "rusd.hwmon_poll_mask":
        "(NV00DE_RUSD_POLL_CLOCK | NV00DE_RUSD_POLL_PERF | NV00DE_RUSD_POLL_POWER | NV00DE_RUSD_POLL_THERMAL)",
    "rusd.clk": "offsetof(NV00DE_SHARED_DATA, clkPublicDomainInfos.lastModifiedTimestamp)",
    "rusd.clk.sizeof": "sizeof(RUSD_CLK_PUBLIC_DOMAIN_INFOS)",
    "rusd.clk.graphics_khz":
        "offsetof(NV00DE_SHARED_DATA, clkPublicDomainInfos.info[RUSD_CLK_PUBLIC_DOMAIN_GRAPHICS].actualClkKHz)",
    "rusd.clk.memory_khz":
        "offsetof(NV00DE_SHARED_DATA, clkPublicDomainInfos.info[RUSD_CLK_PUBLIC_DOMAIN_MEMORY].actualClkKHz)",
    "rusd.pstate": "offsetof(NV00DE_SHARED_DATA, perfCurrentPstate.lastModifiedTimestamp)",
    "rusd.pstate.sizeof": "sizeof(RUSD_PERF_CURRENT_PSTATE)",
    "rusd.pstate.current": "offsetof(NV00DE_SHARED_DATA, perfCurrentPstate.currentPstate)",
    "rusd.power_limit": "offsetof(NV00DE_SHARED_DATA, powerLimitGpu.lastModifiedTimestamp)",
    "rusd.power_limit.sizeof": "sizeof(RUSD_POWER_LIMITS)",
    "rusd.power_limit.enforced_mw": "offsetof(NV00DE_SHARED_DATA, powerLimitGpu.info.enforcedmW)",
    "rusd.temp_gpu": "offsetof(NV00DE_SHARED_DATA, temperatures[RUSD_TEMPERATURE_TYPE_GPU].lastModifiedTimestamp)",
    "rusd.temp_gpu.sizeof": "sizeof(RUSD_TEMPERATURE)",
    "rusd.temp_gpu.value": "offsetof(NV00DE_SHARED_DATA, temperatures[RUSD_TEMPERATURE_TYPE_GPU].temperature)",
    "rusd.inst_power": "offsetof(NV00DE_SHARED_DATA, instPowerUsage.lastModifiedTimestamp)",
    "rusd.inst_power.sizeof": "sizeof(RUSD_INST_POWER_USAGE)",
    "rusd.inst_power.gpu_mw": "offsetof(NV00DE_SHARED_DATA, instPowerUsage.info.instGpuPower)",
    "rusd.ts_first": ("(offsetof(RUSD_CLK_PUBLIC_DOMAIN_INFOS, lastModifiedTimestamp)"
                      " | offsetof(RUSD_PERF_CURRENT_PSTATE, lastModifiedTimestamp)"
                      " | offsetof(RUSD_POWER_LIMITS, lastModifiedTimestamp)"
                      " | offsetof(RUSD_TEMPERATURE, lastModifiedTimestamp)"
                      " | offsetof(RUSD_INST_POWER_USAGE, lastModifiedTimestamp))"),
    "RUSD_SEQ_START": "RUSD_SEQ_START",
    "RUSD_TIMESTAMP_INVALID": "RUSD_TIMESTAMP_INVALID",
    "RUSD_TIMESTAMP_WRITE_IN_PROGRESS": "RUSD_TIMESTAMP_WRITE_IN_PROGRESS",
    "NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA": "NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA",
    "NV2080_CTRL_CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL":
        "NV2080_CTRL_CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL",
    "NV2080_CTRL_CMD_RUSD_GET_SUPPORTED_FEATURES": "NV2080_CTRL_CMD_RUSD_GET_SUPPORTED_FEATURES",
    "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_DEFAULT": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_DEFAULT",
    "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_TESLA": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_TESLA",
    "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_MIN": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_MIN",
}

# Values nvdriver's GMCAPI code keeps as constants (the procedure is written against them), 615.71.09's. Values
# marked "shared" are the 620 constants in gsp_rpc.rs, which a release's headers must equal for the 620 framing
# code to be reusable; the others are constants of src/nvidia/src/gpu/gsp_gmc.rs and kernel/ga10x_gsp.rs. A
# difference is reported as needing code. `None`: recorded only, reported when it changes between releases.
INVARIANTS = {
    "elem.sizeof": 40, "elem.mctpMagic": 0, "elem.mctpPayloadSize": 4, "elem.mctpHeader": 8, "elem.nvdmHeader": 12,
    "elem.noEncryption.nvdmPayloadSize": 16, "elem.noEncryption.payload": 24, "elem.withEncryption.payload": 40,
    "elem.SIZE_NO_ENCRYPTION": 0x18,      # shared: MSG_ELEM_HDR_620_NO_ENC
    "elem.SIZE_WITH_ENCRYPTION": 0x28,    # shared: MSG_ELEM_HDR_620_WITH_ENC
    "elem.ENCRYPTION_OFFSET": 0x20,       # shared: MSG_ELEM_620_ENC_OFFSET
    "MCTP_MAGIC": 0x4D435450, "MCTP_MAGIC_SEEN": 0x5345454E,
    "mctp.transport_som_eom": 0xC0000001,  # shared: mctp_create_transport_header(1, 1, 0, 0, 0)
    "mctp.nvdm_rm_rpc": 0x2510DE7E,        # shared: mctp_create_nvdm_header(NVDM_TYPE_RM_RPC)
    "mctp.nvdm_gmcapi": 0x2610DE7E,        # shared: mctp_create_nvdm_header(NVDM_TYPE_GMCAPI)
    "NVDM_TYPE_RM_RPC": 0x25, "NVDM_TYPE_GMCAPI": 0x26,
    "rpc.sizeof": 32, "rpc.function": 12, "rpc.length": 8, "rpc.rpc_result": 16, "rpc.sequence": 24,
    "msgqTx.sizeof": 32, "msgqTx.entryOff": 16,
    "gmcapi.sizeof": 40, "gmcapi.command": 0, "gmcapi.size": 4, "gmcapi.sequence": 8, "gmcapi.status": 16,
    "gmcapi.data": 40, "GMCAPI_HEADER_COMMAND_ID_MASK": 0xFFFFFF,
    "GMCAPI_CMD_GSP_INIT": 0x10001, "GMCAPI_CMD_EXEC_GENERIC_BOOTLOADER": 0x10002,
    "GMCAPI_CMD_EXEC_HS_BINARY": 0x10003, "GMCAPI_CMD_GSP_SUSPEND": 0x10004, "GMCAPI_CMD_GSP_RESUME_DONE": 0x10005,
    "fn.FREE": 10, "fn.UNLOADING_GUEST_DRIVER": 47, "fn.GET_GSP_STATIC_INFO": 65, "fn.GSP_SET_SYSTEM_INFO": 72,
    "fn.SET_REGISTRY": 73, "fn.GSP_RM_CONTROL": 76, "fn.GSP_RM_ALLOC": 103,
    "ev.GSP_INIT_DONE": 0x1001, "ev.GSP_RUN_CPU_SEQUENCER": 0x1002, "ev.POST_EVENT": 0x1003,
    "ev.RC_TRIGGERED": 0x1004, "ev.MMU_FAULT_QUEUED": 0x1005, "ev.OS_ERROR_LOG": 0x1006,
    "ev.UCODE_LIBOS_PRINT": 0x100C, "ev.PERF_BRIDGELESS_INFO_UPDATE": 0x100F, "ev.GSP_LOCKDOWN_NOTICE": 0x101C,
    "ev.GSP_POST_NOCAT_RECORD": 0x1020,
    "GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE": 0x1000000,  # shared: gsp_rpc.rs
    "GMCAPI_FLAGS_FIRE_AND_FORGET": 1,                 # profile/gmc_keys.rs gmcapi::FLAGS_FIRE_AND_FORGET
    "RM_PAGE_SIZE": 4096, "RM_PAGE_SHIFT": 12,         # gsp_gmc.rs RM_PAGE_SIZE / RM_PAGE_SHIFT
    # gsp_gmc.rs generic_bl: GenericBlParams layout and the aperture selection of s_setupLoaderAperture
    "genbl.sizeof": 112, "genbl.dmemDesc": 0, "genbl.dmemDescSize": 0x54, "genbl.addrSpace": 0x58,
    "genbl.cpuCacheAttrib": 0x5c, "bldesc.sizeof": 0x54, "bldesc.ctxDma": 0x20,
    "ADDR_SYSMEM": 1, "ADDR_FBMEM": 2, "NV_MEMORY_CACHED": 0, "NV_MEMORY_UNCACHED": 1,
    "wpr.sizeof": None, "wpr.revision": None, "wpr.pagingConfig": None, "wpr.flags": None,
    "GSP_FW_WPR_META_REVISION": None,
    "static.sizeof": None,
    # rmapi::rusd::read_section (RusdReadData): every section nvdriver reads starts with its timestamp, and the
    # timestamp encoding
    "rusd.ts_first": 0, "RUSD_SEQ_START": 0xFF00000000000000, "RUSD_TIMESTAMP_INVALID": 0,
    "RUSD_TIMESTAMP_WRITE_IN_PROGRESS": 0xFFFFFFFFFFFFFFFF,
}

# the other named members of GspFwWprMeta, for the field table of `tools/bootdump_diff.py` (the union members
# `partitionRpc*`, `elf*` and `gspFwHeapFreeList*` are not named there: their bytes are compared raw)
FACTS.update({f"wpr.{member}": f"offsetof(GspFwWprMeta, {member})" for member in (
    "magic", "sysmemAddrOfRadix3Elf", "sizeOfRadix3Elf", "sysmemAddrOfBootloader", "sizeOfBootloader",
    "bootloaderCodeOffset", "bootloaderDataOffset", "bootloaderManifestOffset", "sysmemAddrOfSignature",
    "sizeOfSignature", "gspFwRsvdStart", "nonWprHeapOffset", "nonWprHeapSize", "gspFwWprStart", "gspFwHeapOffset",
    "gspFwHeapSize", "gspFwOffset", "bootBinOffset", "frtsOffset", "frtsSize", "gspFwWprEnd", "fbSize",
    "vgaWorkspaceOffset", "vgaWorkspaceSize", "bootCount", "sysmemAddrOfCrashReportQueue",
    "sizeOfCrashReportQueue", "gspFwHeapVfPartitionCount", "pmuReservedSize", "verified")})

# facts of a member some releases lack: fact -> (header under src/nvidia, member). The probe leaves such a fact out
# when the header does not name the member, so the fact is absent from that release's facts.json.
OPTIONAL_FACTS = {"fmc.gspTdispParams": ("arch/nvalloc/common/inc/gsp/gspifpub.h", "gspTdispParams")}

PRELUDE_SOURCE = "src/kernel/gpu/gsp/message_queue_cpu.c"
EXTRA_HEADERS = (
    "gsp/gsp_fw_wpr_meta.h", "gpu/gsp/gsp_init_args.h", "libos_init_args.h", "msgq/msgq_priv.h",
    "gpu/gsp/gsp_static_config.h", "gmcapi/gmcapi_base.h", "gmcapi/gmcapi_gsp.h", "mctp_format.h",
    "nvdm_format.h", "vgpu/rpc_global_enums.h", "gpu/mem_mgr/rm_page_size.h", "rmgspseq.h",
    "ctrl/ctrl2080.h", "ctrl/ctrl0080.h", "gpu/fifo/engine_info.h", "alloc/alloc_channel.h", "class/cla06c.h",
    "class/cl00de.h", "nvrm_registry.h", "gpu/gsp/gsp_fw_heap.h", "gsp/gspifpub.h",
)

# profile field (`DriverProfile` path in src/nvidia/src/profile.rs) -> header fact
PROFILE_FACTS = {
    "layout.queue.element_hdr_bytes": "elem.SIZE_NO_ENCRYPTION",
    "layout.rm_args.bytes": "args.sizeof", "layout.rm_args.magic": "args.magic", "layout.rm_args.size": "args.size",
    "layout.rm_args.flags": "args.flags", "layout.rm_args.mq_flags": "args.mq.flags",
    "layout.rm_args.mq_shared_mem_pa": "args.mq.sharedMemPhysAddr",
    "layout.rm_args.mq_cmd_queue_offset": "args.mq.cmdQueueOffset",
    "layout.rm_args.mq_stat_queue_offset": "args.mq.statQueueOffset",
    "layout.rm_args.mq_element_hdr_size": "args.mq.queueElementHdrSize",
    "layout.rm_args.mq_element_size_min": "args.mq.queueElementSizeMin",
    "layout.rm_args.mq_element_size_max": "args.mq.queueElementSizeMax",
    "layout.rm_args.mq_header_align": "args.mq.queueHeaderAlign",
    "layout.rm_args.mq_element_align": "args.mq.queueElementAlign",
    "layout.rm_args.mq_pte_count": "args.mq.pageTableEntryCount", "layout.rm_args.sr_init": "args.srInitArguments",
    "layout.rm_args.gpu_instance": "args.gpuInstance", "layout.rm_args.profiler": "args.profilerArgs",
    "layout.rm_args.sysmem_heap": "args.sysmemHeapArgs", "layout.rm_args.rm_state_monitor": "args.rmStateMonitorBufferArgs",
    "layout.rm_args.bindata": "args.bindataArgs", "layout.rm_args.vbios_override": "args.vbiosOverrideArgs",
    "layout.rm_args.magic_value": "GSP_ARGUMENTS_MAGIC_VALUE",
    "layout.rm_args.flag_in_pm_transition": "GSP_ARGUMENTS_FLAG_IN_PM_TRANSITION",
    "layout.rm_args.flag_stack_in_dmem": "GSP_ARGUMENTS_FLAG_STACK_IN_DMEM",
    "layout.rm_args.mq_flag_encryption": "MESSAGE_QUEUE_INIT_FLAG_ENCRYPTION",
    "layout.gmc.max_rpc_size": "maxRpcSize",
    "layout.gmc.err_invalid_command_id": "NV_ERR_GMCAPI_INVALID_COMMAND_ID",
    "layout.gmc.err_request_size_too_large": "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_LARGE",
    "layout.gmc.err_request_size_too_small": "NV_ERR_GMCAPI_REQUEST_SIZE_TOO_SMALL",
    "layout.gmc.err_max_response_size_too_small": "NV_ERR_GMCAPI_MAX_RESPONSE_SIZE_TOO_SMALL",
    "layout.gmc.err_internal_rm_error": "NV_ERR_GMCAPI_INTERNAL_RM_ERROR",
    "layout.hs.bytes": "hs.sizeof", "layout.hs.imem_phys_addr": "hs.imemPhysAddr",
    "layout.hs.dmem_phys_addr": "hs.dmemPhysAddr", "layout.hs.ucode_imem_va": "hs.ucodeImemVA",
    "layout.hs.ucode_imem_pa": "hs.ucodeImemPA", "layout.hs.ucode_imem_size": "hs.ucodeImemSize",
    "layout.hs.ucode_dmem_va": "hs.ucodeDmemVA", "layout.hs.ucode_dmem_pa": "hs.ucodeDmemPA",
    "layout.hs.ucode_dmem_size": "hs.ucodeDmemSize", "layout.hs.hs_sig_dmem_addr": "hs.hsSigDmemAddr",
    "layout.hs.engine_id_mask": "hs.engineIdMask", "layout.hs.ucode_id": "hs.ucodeId",
    "layout.rm.kgr_get_info_bytes": "kgr_get_info.sizeof",
    "layout.rm.gr_info_index_max_subcontext_count": "NV0080_CTRL_GR_INFO_INDEX_MAX_SUBCONTEXT_COUNT",
    "layout.rm.device_info_table_bytes": "devinfo.sizeof",
    "layout.rm.device_info_entries": "devinfo.entries",
    "layout.rm.device_info_entry_bytes": "devinfo.entry.sizeof",
    "layout.rm.engine_info_type_rm_engine_type": "ENGINE_INFO_TYPE_RM_ENGINE_TYPE",
    "layout.rm.engine_info_type_runlist": "ENGINE_INFO_TYPE_RUNLIST",
    "layout.rm.gr_get_info_v2_bytes": "gr_info_v2.sizeof",
    "layout.rm.gr_get_info_v2_route": "gr_info_v2.grRouteInfo",
    "layout.rm.gr_info_max_size": "NV2080_CTRL_GR_INFO_MAX_SIZE",
    "layout.rm.gpu_info_max_list_size": "NV2080_CTRL_GPU_INFO_MAX_LIST_SIZE",
    "layout.rm.channel_group_alloc_bytes": "tsg.sizeof",
    "layout.rm.channel_alloc.bytes": "chan.sizeof",
    "layout.rm.channel_alloc.user_end": "chan.hObjectEccError.end",
    "layout.rm.channel_alloc.h_userd_memory": "chan.hUserdMemory",
    "layout.rm.channel_alloc.userd_offset": "chan.userdOffset",
    "layout.rm.channel_alloc.engine_type": "chan.engineType",
    "layout.rm.channel_alloc.cid": "chan.cid",
    "layout.rm.channel_alloc.sub_device_id": "chan.subDeviceId",
    "layout.rm.channel_alloc.instance_mem": "chan.instanceMem",
    "layout.rm.channel_alloc.userd_mem": "chan.userdMem",
    "layout.rm.channel_alloc.ramfc_mem": "chan.ramfcMem",
    "layout.rm.channel_alloc.mthdbuf_mem": "chan.mthdbufMem",
    "layout.rm.channel_alloc.h_phys_channel_group": "chan.hPhysChannelGroup",
    "layout.rm.channel_alloc.internal_flags": "chan.internalFlags",
    "layout.rm.channel_alloc.error_notifier_mem": "chan.errorNotifierMem",
    "layout.rm.channel_alloc.process_id": "chan.ProcessID",
    "rusd.shared_data_bytes": "rusd.sizeof",
    "rusd.cmd_init": "NV2080_CTRL_CMD_INTERNAL_INIT_USER_SHARED_DATA",
    "rusd.cmd_set_data_poll": "NV2080_CTRL_CMD_INTERNAL_USER_SHARED_DATA_SET_DATA_POLL",
    "rusd.cmd_get_supported_features": "NV2080_CTRL_CMD_RUSD_GET_SUPPORTED_FEATURES",
    "rusd.poll_interval_default_ms": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_DEFAULT",
    "rusd.poll_interval_tesla_ms": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_TESLA",
    "rusd.poll_interval_min_ms": "NV_REG_STR_RM_RUSD_POLLING_INTERVAL_MIN",
    "rusd.telemetry.poll_mask": "rusd.hwmon_poll_mask",
    "rusd.telemetry.clk": "rusd.clk", "rusd.telemetry.clk_bytes": "rusd.clk.sizeof",
    "rusd.telemetry.clk_graphics_khz": "rusd.clk.graphics_khz", "rusd.telemetry.clk_memory_khz": "rusd.clk.memory_khz",
    "rusd.telemetry.pstate": "rusd.pstate", "rusd.telemetry.pstate_bytes": "rusd.pstate.sizeof",
    "rusd.telemetry.pstate_current": "rusd.pstate.current",
    "rusd.telemetry.power_limit": "rusd.power_limit", "rusd.telemetry.power_limit_bytes": "rusd.power_limit.sizeof",
    "rusd.telemetry.power_limit_enforced_mw": "rusd.power_limit.enforced_mw",
    "rusd.telemetry.temp_gpu": "rusd.temp_gpu", "rusd.telemetry.temp_gpu_bytes": "rusd.temp_gpu.sizeof",
    "rusd.telemetry.temp_gpu_value": "rusd.temp_gpu.value",
    "rusd.telemetry.inst_power": "rusd.inst_power", "rusd.telemetry.inst_power_bytes": "rusd.inst_power.sizeof",
    "rusd.telemetry.inst_power_gpu_mw": "rusd.inst_power.gpu_mw",
    # `_kgspCalculateFwHeapSize` inputs (gsp_fw_heap.h); chip HAL picks carveout/base/reclaim/min
    "layout.fw_heap.os_size_libos2": "heap.OS_SIZE_LIBOS2",
    "layout.fw_heap.os_size_libos3_baremetal": "heap.OS_SIZE_LIBOS3_BAREMETAL",
    "layout.fw_heap.base_rm_size_tu10x": "heap.BASE_RM_SIZE_TU10X",
    "layout.fw_heap.base_rm_size_gh100": "heap.BASE_RM_SIZE_GH100",
    "layout.fw_heap.size_per_gb": "heap.SIZE_PER_GB",
    "layout.fw_heap.client_alloc_size": "heap.CLIENT_ALLOC_SIZE",
    "layout.fw_heap.libos2_min_mb": "heap.LIBOS2_MIN_MB",
    "layout.fw_heap.libos2_max_mb": "heap.LIBOS2_MAX_MB",
    "layout.fw_heap.libos3_baremetal_min_mb": "heap.LIBOS3_BAREMETAL_MIN_MB",
    "layout.fw_heap.libos3_baremetal_max_mb": "heap.LIBOS3_BAREMETAL_MAX_MB",
    # GSP_FMC_BOOT_PARAMS (gspifpub.h); a release without the R620-shaped layout stores bytes=0 via profile_values
    "layout.fmc.bytes": "fmc.sizeof",
    "layout.fmc.boot_gsp_rm_params": "fmc.bootGspRmParams",
    "layout.fmc.gsp_rm_params": "fmc.gspRmParams",
    "layout.fmc.gsp_rm_mem_params": "fmc.gspRmMemParams",
    "layout.fmc.gsp_tdisp_params": "fmc.gspTdispParams",
}

# Values that are local to a .c function (or a registry default), read from the source text:
# profile field -> (file under the tree root, regex with one group, base)
PROFILE_SOURCE_FACTS = {
    "layout.queue.command_queue_bytes": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                         r"defaultCommandQueueSize\s*=\s*(0x[0-9a-fA-F]+);", 16),
    "layout.queue.status_queue_bytes": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                        r"defaultStatusQueueSize\s*=\s*(0x[0-9a-fA-F]+);", 16),
    "layout.queue.header_align": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                  r"queueHeaderAlign\s*=\s*(\d+);", 10),
    "layout.hs.dmem_va_invalid": ("src/nvidia/inc/kernel/gpu/falcon/falcon_common.h",
                                  r"#define FLCN_DMEM_VA_INVALID\s+(0x[0-9a-fA-F]+)", 16),
    "defaults.imex_channel_count": ("kernel-open/nvidia/nv-reg.h",
                                    r"NV_DEFINE_REG_ENTRY_GLOBAL\(__NV_IMEX_CHANNEL_COUNT,\s*(\d+)\)", 10),
}
# Values a release has only when it uses them: profile field -> (file, regex with the value, base, file, regex of the
# use, regex of any mention). When the use is in the tree the value must be found exactly once (else MISSING); when the
# file names the key nowhere it is 0; a mention whose use is not recognised, or a missing file, is MISSING.
PROFILE_SOURCE_FACTS_IF_USED = {
    # the DEFAULT_TIMEOUT_US triple _kgspEncodeSystemInfo sends (620.85.02 and later)
    f"defaults.timeout_us_{name.lower()}": (
        "src/nvidia/generated/g_gpu_nvoc.h", rf"#define NV_GPU_DEFAULT_TIMEOUT_US_{name}\s+\((\d+)U?\)", 10,
        "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c",
        rf"\bDEFAULT_TIMEOUT_US_{name}\s*,\s*\(?\s*NV_GPU_DEFAULT_TIMEOUT_US_{name}\s*\)?",
        rf"\b(?:NV_GPU_)?DEFAULT_TIMEOUT_US_{name}\b")
    for name in ("VGPU", "GRAPHICS_MODE", "COMPUTE_MODE")
}
# Bytes from `(N << S)` reclaim macros (620.73.04+); 0 when the release has no ucode-reclaim term. A pattern with two
# groups is a shifted value (`_captured_value`).
# OOMRPT: 0 when gsp_oom_report.h / the use is absent (615); else 16 KiB from `(N * 1024)`.
PROFILE_SOURCE_FACTS_IF_USED.update({
    "layout.oom_report_bytes": (
        "src/nvidia/inc/kernel/diagnostics/gsp_oom_report.h",
        r"#define\s+GSP_OOM_REPORT_BUFFER_SIZE\s+\((\d+)U?\s*\*\s*1024U?\)", 10,
        "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c",
        r"\bGSP_OOM_REPORT_BUFFER_SIZE\b",
        r"\bGSP_OOM_REPORT_BUFFER_SIZE\b|OOMRPT|oom_report",
    ),
    "layout.fw_heap.ucode_reclaim_tu10x": (
        "src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h",
        r"#define GSP_FW_HEAP_PARAM_UCODE_RECLAIM_TU10X\s+\((\d+)\s*<<\s*(\d+)\)", 10,
        "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c",
        r"\bfwHeapParamUcodeReclaim\b",
        r"\bfwHeapParamUcodeReclaim\b|UCODE_RECLAIM",
    ),
    "layout.fw_heap.ucode_reclaim_ga10x": (
        "src/nvidia/inc/kernel/gpu/gsp/gsp_fw_heap.h",
        r"#define GSP_FW_HEAP_PARAM_UCODE_RECLAIM_GA10X\s+\((\d+)\s*<<\s*(\d+)\)", 10,
        "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c",
        r"\bfwHeapParamUcodeReclaim\b",
        r"\bfwHeapParamUcodeReclaim\b|UCODE_RECLAIM",
    ),
})
# Values written as an expression in a .c function: profile field -> (file under the tree root, regex that must
# match, expression over the header facts)
PROFILE_SOURCE_EXPR = {
    "layout.queue.element_size_min": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                      r"queueElementSizeMin\s*=\s*RM_PAGE_SIZE;", "RM_PAGE_SIZE"),
    "layout.queue.element_size_max": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                      r"queueElementSizeMax\s*=\s*RM_PAGE_SIZE \* 16;", "RM_PAGE_SIZE*16"),
    "layout.queue.element_align": ("src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c",
                                   r"queueElementAlign\s*=\s*RM_PAGE_SHIFT;", "RM_PAGE_SHIFT"),
    "layout.gmc.gsp_init_max_response": ("src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c",
                                         r"NvU32 maxStaticInfoDataSize = 48 \* 1024;", "48 * 1024"),
}

# Behaviour a release has in one of a few known code shapes: profile field -> (file, [(regex, value), ...]). Exactly
# one of the regexes must match, exactly once; anything else is missing (the code changed and needs a new look).
PROFILE_SOURCE_CHOICE = {
    # `is_fatal` of a fetched replayable fault (`fetch_fault_buffer_entries`): 615 makes every fatal type fatal,
    # 620 and later never a prefetch (uvm_gpu_replayable_faults.c, 615:900, 620:905-906)
    "uvm_faults.prefetch_fatal": (
        "kernel-open/nvidia-uvm/uvm_gpu_replayable_faults.c",
        [(r"current_entry->is_fatal\s*=\s*\(current_entry->fault_type\s*>=\s*UVM_FAULT_TYPE_FATAL\);", True),
         (r"current_entry->is_fatal\s*=\s*\(current_entry->fault_type\s*>=\s*UVM_FAULT_TYPE_FATAL\)\s*&&\s*"
          r"\(current_entry->fault_access_type\s*!=\s*UVM_FAULT_ACCESS_TYPE_PREFETCH\);", False)]),
}


def _live_source(path: Path) -> str:
    """The file without its C comments, so a commented-out assignment is not taken for the live one."""
    return re.sub(r"/\*.*?\*/|//[^\n]*", " ", path.read_text(), flags=re.S)


def _captured_value(m: re.Match, base: int) -> int:
    """The number a source pattern captured: group 1, shifted left by group 2 when the pattern has one."""
    value = int(m.group(1), base)
    return value << int(m.group(2)) if m.re.groups > 1 else value


def profile_values(root: Path, facts: dict, prefix: str = "") -> tuple:
    """Profile field -> value, and the fields that could not be determined (field -> reason), of the fields that
    start with `prefix`. A source pattern must match exactly once in the file's code (comments removed); several
    matches are ambiguous."""
    values, missing = {}, {}
    for field, fact in PROFILE_FACTS.items():
        if not field.startswith(prefix):
            continue
        if fact in facts:
            values[field] = facts[fact]
        else:
            missing[field] = f"fact {fact} not produced"
    for field, (rel, pattern, base) in PROFILE_SOURCE_FACTS.items():
        if not field.startswith(prefix):
            continue
        path = root / rel
        found = [m.group(1) for m in re.finditer(pattern, _live_source(path))] if path.is_file() else []
        if len(found) == 1:
            values[field] = int(found[0], base)
        elif found:
            missing[field] = f"{rel}: /{pattern}/ matches {len(found)} times ({found}): ambiguous"
        else:
            missing[field] = f"{rel}: /{pattern}/ not found"
    for field, (rel, pattern, base, use_rel, use, mention) in PROFILE_SOURCE_FACTS_IF_USED.items():
        if not field.startswith(prefix):
            continue
        # 0 only when the user's file is there and names the key nowhere; a use not recognised is missing, not 0
        use_path = root / use_rel
        if not use_path.is_file():
            missing[field] = f"{use_rel} not found: cannot tell whether the release uses it"
            continue
        live = _live_source(use_path)
        if not re.search(use, live):
            if re.search(mention, live):
                missing[field] = f"{use_rel}: named but its use is not /{use}/"
            else:
                values[field] = 0
            continue
        path = root / rel
        found = [_captured_value(m, base) for m in re.finditer(pattern, _live_source(path))] if path.is_file() else []
        if len(found) == 1:
            # OOM header is `(N * 1024)`; reclaim uses `N << S` via `_captured_value`.
            values[field] = found[0] * 1024 if field == "layout.oom_report_bytes" else found[0]
        else:
            missing[field] = f"{rel}: /{pattern}/ matches {len(found)} times ({found}), used in {use_rel}"
    for field, (rel, choices) in PROFILE_SOURCE_CHOICE.items():
        if not field.startswith(prefix):
            continue
        path = root / rel
        live = _live_source(path) if path.is_file() else ""
        hits = [(value, len(re.findall(pattern, live))) for pattern, value in choices]
        found = [value for value, n in hits if n == 1]
        if len(found) == 1 and sum(n for _, n in hits) == 1:
            values[field] = found[0]
        else:
            missing[field] = f"{rel}: {[n for _, n in hits]} matches of the known shapes: none or ambiguous"
    # Usable R620-shaped FMC layout requires gspTdispParams (620+). Else store bytes=0 so GB20x is refused, and zero
    # the offsets. Decided from the facts: a field has the same value whatever other fields the prefix selects.
    if PROFILE_FACTS["layout.fmc.bytes"] in facts and "fmc.gspTdispParams" not in facts:
        for k in ("bytes", "boot_gsp_rm_params", "gsp_rm_params", "gsp_rm_mem_params", "gsp_tdisp_params"):
            if f"layout.fmc.{k}".startswith(prefix):
                values[f"layout.fmc.{k}"] = 0
        missing.pop("layout.fmc.gsp_tdisp_params", None)
    for field, (rel, pattern, expr) in PROFILE_SOURCE_EXPR.items():
        if not field.startswith(prefix):
            continue
        path = root / rel
        n = len(re.findall(pattern, _live_source(path))) if path.is_file() else 0
        if n == 1:
            values[field] = _eval_fact_expr(expr, facts)
        else:
            missing[field] = (f"{rel}: /{pattern}/ matches {n} times" if n
                              else f"{rel}: /{pattern}/ not found (the expression changed)")
    return values, missing


_EXPR_UNARY_OPS = {
    ast.UAdd: operator.pos,
    ast.USub: operator.neg,
}
_EXPR_BIN_OPS = {
    ast.Add: operator.add,
    ast.Sub: operator.sub,
    ast.Mult: operator.mul,
    ast.FloorDiv: operator.floordiv,
    ast.LShift: operator.lshift,
    ast.RShift: operator.rshift,
}


def _eval_fact_expr(expr: str, facts: dict) -> int:
    """Safely evaluate an integer arithmetic expression over `facts` without eval()."""
    def _eval(node: ast.AST) -> int:
        if isinstance(node, ast.Expression):
            return _eval(node.body)
        if isinstance(node, ast.Constant) and type(node.value) is int:
            return node.value
        if isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load):
            if node.id not in facts or type(facts[node.id]) is not int:
                raise ValueError(f"missing integer fact {node.id!r} in {expr!r}")
            return facts[node.id]
        if isinstance(node, ast.UnaryOp) and type(node.op) in _EXPR_UNARY_OPS:
            return _EXPR_UNARY_OPS[type(node.op)](_eval(node.operand))
        if isinstance(node, ast.BinOp) and type(node.op) in _EXPR_BIN_OPS:
            lhs, rhs = _eval(node.left), _eval(node.right)
            if isinstance(node.op, (ast.LShift, ast.RShift)) and not (0 <= rhs <= 64):
                raise ValueError(f"shift count {rhs} out of range 0..64 in {expr!r}")
            return _EXPR_BIN_OPS[type(node.op)](lhs, rhs)
        raise ValueError(f"unsupported expression node {type(node).__name__} in {expr!r}")

    return _eval(ast.parse(expr.strip(), mode="eval"))



def identity(root: Path) -> dict:
    """The build identity of the release (`nvBldVer.h`, `version.mk`) as the open-kernel RM reports it: a
    non-buildmeister build, so `NV_BUILD_CHANGELIST_NUM` is `NV_BUILD_CL` (0)."""
    probe = "\n".join([
        "#include <stdio.h>", '#include "nvBldVer.h"', "int main(void) {",
        'printf("%s\\n%s\\n%s\\n%u\\n%u\\n", NV_BUILD_BRANCH_VERSION, STRINGIZE(NV_BUILD_BRANCH), '
        "NV_DISPLAY_DRIVER_TITLE, (unsigned)NV_BUILD_CHANGELIST_NUM, (unsigned)NV_LAST_OFFICIAL_CHANGELIST_NUM);",
        "return 0; }", ""])
    with tempfile.TemporaryDirectory() as tmp:
        src, exe = Path(tmp) / "bld.c", Path(tmp) / "bld"
        src.write_text(probe)
        r = _run_bounded(
            ["gcc", "-w", "-DNV_LINUX", "-I", str(root / "src/common/inc"), str(src), "-o", str(exe)],
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-3000:])
            raise SystemExit("identity probe failed")
        run_res = _run_bounded([str(exe)], timeout=PROBE_TIMEOUT)
        run_res.check_returncode()
        out = run_res.stdout.splitlines()
    return {"version": tree_version(root), "build_version": out[0], "branch": out[1], "title": out[2],
            "changelist": int(out[3]), "official_changelist": int(out[4])}


def check_invariants(facts: dict) -> dict:
    """INVARIANTS entries whose value differs (a `None` entry is only recorded)."""
    return {k: {"nvdriver": v, "release": facts.get(k)} for k, v in INVARIANTS.items()
            if v is not None and facts.get(k) != v}


DEFINES = ("-DNVCPU_X86_64", "-DNV_LINUX", "-DNVOS_IS_UNIX")


def checkout(path: str, what: str = "--root") -> Path:
    """`path` as an absolute open-gpu-kernel-modules checkout (it has `version.mk`); otherwise the tool stops with a
    message that names the path and where it came from, instead of failing later on a missing source file."""
    if not path:
        raise SystemExit(f"{what} is not set: it must point at an open-gpu-kernel-modules checkout")
    root = Path(path).expanduser().resolve()
    if not root.is_dir():
        raise SystemExit(f"{what} = {root}: no such directory")
    if not (root / "version.mk").is_file():
        raise SystemExit(f"{what} = {root}: not an open-gpu-kernel-modules checkout (no version.mk)")
    return root


def tree_version(root: Path) -> str:
    text = (root / "version.mk").read_text()
    m = re.search(r"^NVIDIA_VERSION\s*=\s*(\S+)", text, re.MULTILINE)
    return m.group(1) if m else ""


def checkout_release(path: str, what: str, release: str) -> Path:
    """[`checkout`] that also requires the tree's `NVIDIA_VERSION` to be `release` (a full version such as
    `580.178.04`, or a major such as `615`), so two trees passed in the wrong order or twice the same release are
    refused before anything is compared."""
    root = checkout(path, what)
    version = tree_version(root)
    ok = version == release if release.count(".") == 2 else version.startswith(release + ".")
    if not ok:
        raise SystemExit(f"{what} = {root}: NVIDIA_VERSION {version or '(none)'}, expected {release}")
    return root


def makefile_flags(rm: Path) -> list:
    """`CFLAGS +=` include paths, defines and forced includes of src/nvidia/Makefile, made absolute."""
    text = (rm / "Makefile").read_text().splitlines()
    mbed = ""
    for line in text:
        m = re.match(r"\s*MBEDTLS_VERSION\s*\??:?=\s*(\S+)", line)
        if m:
            mbed = m.group(1)
    common = (rm / ".." / "common").resolve()
    flags = []
    for line in text:
        m = re.match(r"\s*CFLAGS\s*\+=\s*(.*)", line)
        if not m:
            continue
        if m.group(1).strip() == "$(CONDITIONAL_CFLAGS)":
            continue  # code generation and hardening flags only (-fcf-protection, -fno-jump-tables, ...)
        # one line may carry several flags (`CFLAGS += -I a -I b -DX`): split into tokens first and expand the path
        # variables inside each, so a path with a space stays one argument
        tokens = [t.replace("$(SRC_COMMON)", str(common)).replace("$(MBEDTLS_VERSION)", mbed)
                  for t in shlex.split(m.group(1), comments=True)]
        if any("$(" in t for t in tokens):
            # an unresolved variable could hide -D/-I flags the probe needs: refuse rather than drop them
            raise SystemExit(f"{rm / 'Makefile'}: cannot expand `{line.strip()}`; extend makefile_flags")
        i = 0
        while i < len(tokens):
            tok = tokens[i]
            if tok in ("-I", "-include"):
                if i + 1 >= len(tokens):
                    raise SystemExit(f"{rm / 'Makefile'}: `{tok}` without an argument in `{line.strip()}`")
                arg = tokens[i + 1]
                i += 2
            elif tok.startswith("-I") or (tok.startswith("-include") and len(tok) > len("-include")):
                arg = tok[len("-include"):] if tok.startswith("-include") else tok[2:]
                tok = "-include" if tok.startswith("-include") else "-I"
                i += 1
            else:
                if tok.startswith("-D"):
                    flags.append(tok.replace('"', ''))
                i += 1  # code generation and warning flags do not change what the probe sees
                continue
            if tok == "-I":
                flags.append("-I" + (arg if arg.startswith("/") else str((rm / arg).resolve())))
            else:
                flags += ["-include", arg]
    return flags


def probe_source(rm: Path, keys=None, headers=EXTRA_HEADERS) -> str:
    """The probe program printing `keys` (default: every fact the release has) with `headers` included."""
    prelude = []
    for line in (rm / PRELUDE_SOURCE).read_text().splitlines()[:150]:
        if re.match(r"#(include|define|undef)\b", line):
            prelude.append(line)
    lines = ["#include <stdatomic.h>", "#include <stdio.h>", "#include <stddef.h>"] + prelude
    lines += [f'#include "{h}"' for h in headers]
    lines.append("int main(void) {")
    lines.append('    printf("{\\n");')
    if keys is None:
        keys = [k for k in FACTS
                if k not in OPTIONAL_FACTS
                or re.search(rf"\b{OPTIONAL_FACTS[k][1]}\b", (rm / OPTIONAL_FACTS[k][0]).read_text())]
    for i, key in enumerate(keys):
        sep = "," if i + 1 < len(keys) else ""
        lines.append(f'    printf("  \\"{key}\\": %llu{sep}\\n", (unsigned long long)({FACTS[key]}));')
    lines.append('    printf("}\\n");')
    lines.append("    return 0;")
    lines.append("}")
    return "\n".join(lines) + "\n"


def collect(root: Path, keys=None, headers=EXTRA_HEADERS) -> dict:
    rm = root / "src" / "nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "probe.c"
        exe = Path(tmp) / "probe"
        src.write_text(probe_source(rm, keys, headers))
        cmd = ["gcc", "-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), str(src), "-o", str(exe)]
        r = _run_bounded(cmd, cwd=rm, timeout=COMPILE_TIMEOUT)
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-4000:])
            raise SystemExit("probe build failed")
        run_res = _run_bounded([str(exe)], timeout=PROBE_TIMEOUT)
        run_res.check_returncode()
        out = run_res.stdout
    return json.loads(out)


FW_HEAP_PREFIX = "layout.fw_heap."


def fw_heap(root: Path) -> dict:
    """The `_kgspCalculateFwHeapSize` inputs of a release (`layout.fw_heap.*` without the prefix), compiled from its
    gsp_fw_heap.h alone, so a release without the GMCAPI headers (580.178.04) has them too."""
    facts = collect(root, [k for k in FACTS if k.startswith("heap.")], ("gpu/gsp/gsp_fw_heap.h",))
    values, missing = profile_values(root, facts, FW_HEAP_PREFIX)
    if missing:
        raise SystemExit(f"fw_heap facts not determined: {missing}")
    return {f.removeprefix(FW_HEAP_PREFIX): v for f, v in values.items()}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("OPEN_GPU_ROOT", ""),
                    help="open-gpu-kernel-modules checkout at the release's tag (env OPEN_GPU_ROOT)")
    ap.add_argument("--emit", action="store_true", help="print facts, profile values and identity as JSON")
    args = ap.parse_args()
    root = Path(args.root) if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print(json.dumps({"passed": False, "error": "set --root or OPEN_GPU_ROOT to an open-gpu-kernel-modules tree"}))
        return 2
    facts = collect(root)
    if args.emit:
        values, missing = profile_values(root, facts)
        print(json.dumps({"facts": facts, "profile": values, "missing": missing, "identity": identity(root)},
                         indent=2, sort_keys=True))
        return 0
    diffs = check_invariants(facts)
    result = {"passed": not diffs, "source_version": tree_version(root), "checked": len(INVARIANTS), "diffs": diffs}
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if not diffs else 1


if __name__ == "__main__":
    raise SystemExit(main())
