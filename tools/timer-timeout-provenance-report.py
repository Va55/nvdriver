#!/usr/bin/env python3
"""Read-only original580 timeout-provider provenance; no GPU execution."""
from pathlib import Path
import hashlib
import json
import os
import re

ROOT = Path(__file__).resolve().parents[1]
REA = ROOT / 'reports/timer-timeout-provenance-rea'
ANALYSIS_ROOT = Path(os.environ.get('NV_RS_ANALYSIS_ROOT', '/home/geodd/nvidia-driver/analysis-580.178.04'))
SOURCE = ANALYSIS_ROOT / 'reference/open-gpu-kernel-modules-580.178.04'


def evidence(name):
    path = REA / (name + '.rea.json')
    raw = json.loads(path.read_text(encoding='utf-8'))
    data = raw.get('structuredContent') or json.loads(next(block['text'] for block in raw['content'] if block['type'] == 'text'))
    if data['subject']['digest']['sha256'] != '5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b':
        raise SystemExit(f"unexpected digest in {path}")
    procedure = data['normalized_result']['procedure']['name']
    if procedure != name:
        raise SystemExit(f"unexpected procedure {procedure!r} in {path}: expected procedure {name}")
    return data


def main():
    checks = []

    def has(name, *snippets):
        data = evidence(name)
        text = '\n'.join(data['normalized_result']['instructions'])
        for snippet in snippets:
            if not re.search(rf'(?<!\w){re.escape(snippet)}(?!\w)', text):
                raise SystemExit(f"missing expected instruction {snippet!r} in {name}")
            checks.append({'function': name, 'instruction_contains': snippet})

    has('_nv049808rm', 'MOV EDI, 0x87', 'CALL 0x0617b310')
    has('_nv039307rm', 'XOR ECX, ECX', 'CALL 0x067547a0')
    has('_nv040843rm', 'MOV ECX, 0x105', 'CALL 0x067547a0')
    has('_nv055403rm', '0x7a120', '0x4c4b40', 'CALL 0x067547a0')
    has('_nv059486rm', '[0x05fd21d8], 0x0', '[0x05fd21e0], 0x0', '[0x05fd21e8], 0x0', '[0x05fd21a0], EDI')
    has('_nv059487rm', '[RDI + 0xc9c]', '[RDI + 0x1e30]', '[0x05fd21ec], R12D', '[RBX + 0x1e18]')
    has('_nv005825rm', '[RDI + 0x915], 0x1')
    has('_nv031166rm', '[RDI + 0x91d], 0x1', '[RDI + 0x915], 0x0')
    has('_nv039121rm', '[RDI + 0x918], 0x1')
    # Symbolic source names independently corroborate the closed-object offsets.
    header_path = SOURCE / 'src/nvidia/generated/g_gpu_nvoc.h'
    if not header_path.is_file():
        raise SystemExit(f"missing reference header: {header_path} (set NV_RS_ANALYSIS_ROOT)")
    header = header_path.read_text(encoding='utf-8')
    properties = header[header.index('// 124 PDB properties'):].split('NvBool ')
    expected = {0x915: 'IS_CONNECTED', 0x917: 'IN_FULLCHIP_RESET', 0x918: 'IN_SECONDARY_BUS_RESET', 0x919: 'IN_GC6_RESET', 0x926: 'SECONDARY_BUS_RESET_PENDING'}
    for offset, name in expected.items():
        if not properties[offset - 0x908 + 1].startswith('PDB_PROP_GPU_' + name + ';'):
            raise SystemExit(f"unexpected property at {hex(offset)}: expected PDB_PROP_GPU_{name}")
        checks.append({'property_offset': hex(offset), 'name': name})
    records = []
    for path in sorted(REA.glob('_nv*.rea.json')):
        data = evidence(path.name.removesuffix('.rea.json'))
        records.append({'function': data['normalized_result']['procedure']['name'], 'evidence_id': data['evidence_id'], 'file': str(path.relative_to(ROOT)), 'sha256': hashlib.sha256(path.read_bytes()).hexdigest()})
    report = {
        'scope': 'Original580.178.04 selected Linux timeout defaults/provider provenance; read-only. No production edits or physical GPU calls.',
        'binary_sha256': '5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b',
        'timeout_data': {'gpu_offset': '0x1e08', 'fields': {'+0': 'bDefaultOverridden:u8', '+1': 'bScaled:u8', '+4': 'defaultus:u32', '+8': 'defaultResetus:u32', '+c': 'defaultFlags:u32', '+10': 'scale:u32', '+18': 'actual retained OBJGPU pointer'}, 'initialization': '031028 clears computeModeRefCount atGPU1e30 then059507. 059507 stores OBJGPU pointer, calls Linux049687, sets defaults if not overridden, scales defaultus once, calls059487 then059492. Return statuses of these last calls are ignored after execution.', 'ordinary_silicon_non_vgx': {'compute_refcount_zero': {'default_us': 4000000, 'default_flags': 8, 'scale': 1}, 'compute_refcount_positive': {'default_us': 30000000, 'default_flags': 8, 'scale': 1}}, 'mode_updates': '030185 command10 increments; transition0to1 calls059507. command11 decrements/clampsnegative0; reaching0 calls059507. Runtime mode cannot be inferred from BOOT/PCI identity.', 'other_profiles': '049687 VGX default1800000us except extended GSP-client preinitialization4000000us; emulation90e or simulation4de2 sets scale60. These must come from actual selected runtime/OS providers.', 'registry': '059508 reads RmOverrideInternalTimeoutsMs: highbit31 forces low24-bit ms including0; else successful nonzero RmDefaultTimeout ms. Values>u32MAX/1000 saturate bothusfields; override marksData+0. RmDefaultTimeoutFlags key4 mapsOSTIMER8, key8 mapsOSDELAY16. Absent reads preserve values; unavailable provider cannot be fabricated as absent. Mode reinit049687 rewrites default_flags8 and honors overridden/default-scaled booleans.'},
        'thread_database': {'setup_global': '05fd21a0', 'non_compute_ms_global': '05fd21d8:u64', 'compute_ms_global': '05fd21e0:u64', 'compute_gpu_mask_global': '05fd21e8:u32', 'timeout_flags_global': '05fd21ec:u32', 'startup': 'Linux049808 calls059486(0x87). 059486 zeros compute/noncompute intervals and mask, writes setup0x87; timeout_flags is not written by059486. Zero-initialized globals are not sufficient initialized timeout config.', 'setup_flags': '0x87=ENABLED1|TIMEOUT_ENABLED2|SLI_LOGIC4|DO_NOT_INCLUDE_SLEEP_TIME80. No ASSERT10/RESET40/PRINT80000000 default.', 'per_gpu_init': '059487 uses actual GPUc9c gpuInstance bit. Graphics clears bit and sets noncompute_ms=providedus/1000. Compute sets bit and preserves noncompute_ms. Always calls049687 again for compute_ms=(perOSus/1000)*GPU1e18 wrappingu32, zeroextendedu64; timeout_flags=providedflags.', 'initial_ordinary_gpu': 'After actual first ordinary graphics initialization: noncompute_ms4000,compute_ms4000,timeout_flags8,thatinstancebitclear. After first compute reference: compute_ms30000,bitset; prior noncompute interval persists.', 'setup_override': '059485 successfully reads RmThreadStateSetupFlags then replaces global setup flags. No read success means no override; missing registry provider is not evidence of absence.', 'current_node': 'Real _threadStateInitCommon zeroes node, captures actual threadSeq/cpu/flags, enablesfreecallbacks, calls016370 deadline initializer, marksTIMEOUT_INITED20 only on executedNV_OK, and insertsactualcurrentOSthread in map.016370 uses500ms for low4 flagbits, actualDatabase otherwise; nonzero override_ms wins, NODE_DEVICE_INIT80 applies minimum60000ms; enter time initialized once,nextyield now+2s. Missing current node must preserve actual lookupstatus, not synthesize zeroNode.'},
        'gpu_state': {'properties': {hex(k): v for k, v in expected.items()}, 'constructor': '006647 zeroes actual6e70-byte GPU allocation before005722/005825.005825 setsIS_CONNECTED915=true unconditionally. Reset917/918/919/926 remain zero through this data initializer. This is construction-only state, not permission to freeze reset/loss fields forever.', 'connected_updates': '031166 lost-device path setsIS_LOST91d=true,IS_CONNECTED915=false.000802 crashdump temporarily saves915/91d, may set915true/91dfalse for capture, then restores both. Connection is not STATE_INITIALIZED90d/Load completion.', 'reset_updates': '039110 and039123 full-reset routes write917=true after successful reset method;039123 fallback and039121 secondary-reset route write918=true before its reset callback. These are observed methods, not a claim that every method is selected on GV100. All reset paths must update actual same-owner state; removal must force connection false and/or gate access. Global search alone cannot prove all packed/generic setter updates.', 'excluded_false_positive': '052491 writes many property-location bytes to1 enmasse in a second argument; that is not evidence that live GPU reset bits are initialized true. Do not use broad offset grep to infer object identity.'},
        'wait_routes': {'bar2_bind_039307': {'requested_us': 0, 'flags': 0, 'with_initialized_linux_default': '0xa=OSTIMER|USE_THREAD_STATE', 'requires': 'actual current-thread database/node, real yield service, journal on expiry, liveGPUstate. LocalOSclock is still initialized but threadstate governs expiry.'}, 'tlb_040843': {'requested_us': 0, 'flags': '0x105=DEFAULT|BYPASS_THREAD_STATE|BYPASS_CPU_YIELD', 'with_initialized_linux_default': '0x10d=OSTIMER|DEFAULT|BYPASS_THREAD_STATE|BYPASS_CPU_YIELD', 'requires': 'monotonic clock+tick, ownedData/live resetstate, journal on expiry. Neither GPU timer reads nor currentthread/yield calls on this selected route. Callerflush/reset thread operations remain separate required services.'}, 'fecs_055403': {'requested_us': 'scale*500000 silicon;scale*5000000 emulation/simulation', 'flags': '0 silicon/emulation;4 simulation', 'with_initialized_linux_default': '8 silicon (nonzero duration meansUSE_THREAD_STATE is not forced)', 'requires': 'explicit059492 resetcurrentthread before wait, real yield;059505 still consults thread_timeout after localnonexpiry unlessbypass4; actualFECS submit/recoverydiagnosticservices remain mandatory.'}},
        'owner_requirements': ['Data.gpu is nativeOBJGPU pointer identity. RustGpuId must resolve retained same-owner GPU state; BDF, BOOT identity or GPU-ID truncation is not a substitute.', 'Thread compute mask uses actual allocatedgpuInstance, not prepared registry key/devicegroup/PCIid.', 'Construct Data from actual ownedGPUsoftware/runtime+LinuxOSdefaultpolicy+real registry override, retain sameowner for whole wait. No caller-supplied ready/defaultflags.', 'Connected/reset/emulation fields must be read from actual lifecycle owner under serialization; hardware_ready=false is neither disconnected nor in reset.', 'OS_TIMER bypasses hardware PTIMER only. It does not permit unavailable thread/yield/journal providers to return success. TLB0x105 is the proven minimal localOS route; changing BAR2bind/FECS flags would change original behavior.'],
        'validation': {'evidence_assertions': len(checks), 'checks': checks, 'new_runtime_tests': 0, 'reason': 'Read-only investigation; existing original timeout/thread differential suites remain unchanged.'},
        'evidence': records,
        'guidance': ['matching580 source gpu_timeout.c,unix/os.c:2005,unix/osinit.c:275,thread_state.c:228/519/1149,generated/g_gpu_nvoc.h properties and g_gpu_nvoc.c init_dataField', 'existing reports/gpu-pf-constructor.txt and gpu-pf-constructor-validation.json prove zeroed6e70 GPU canonical image and ordered381 constructor writes', 'matching580 kern_gmmu_gm107.c:165 corroborates TLB0x105; existing BAR2bind/TLB and FECS REA indices contain complete selectedcaller evidence']
    }
    (ROOT / 'reports/timer-timeout-provenance.json').write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps({'evidence_assertions': len(checks), 'rea_functions': len(records), 'report': 'reports/timer-timeout-provenance.json'}))


if __name__ == '__main__':
    main()
