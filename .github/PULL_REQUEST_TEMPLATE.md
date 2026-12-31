## Summary

<!-- Briefly describe what this PR fixes or implements and reference related issues (e.g. Fixes #123 or Refs #123). -->

## Provenance & Clean-Room Parity

<!-- For any driver/RM/UVM/HAL logic change, cite exact 580.178.04 (or 620.x) functions, registers, or struct layouts verified via static REA (`[A]`/`[D]`/`[E]`) or observed runtime captures (`[T]`/`[O]`). Keep evidence categories separate. -->

- Evidence category: `[ ] Static REA / disassembly` | `[ ] Offline unit / oracle tests` | `[ ] QEMU EDU / --iommu` | `[ ] Physical silicon (specify GPU)`

## Future-generation integration (when applicable)

- Affected generation/component, reused and changed contracts, and impact on older hardware:
- Evidence and remaining unknowns:
- Human-authored guide updated, or explanation of why no update is needed:
- Relevant domain reviewer requested:
- [ ] Contributor map checked; regenerated only if its domain definitions or guidance changed

## Validation Checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `make modules` + `python3 tools/check_kernel_module.py` (0 GOT, 0 `memcpy`/`memset`/`memmove`, 0 SIMD, stack `<= 1024` B)
- [ ] `make -C src/nvidia audit-codegen` + `python3 tools/check_native_codegen.py`
- [ ] `python3 tests/kernel-module-gate/test_gate_cases.py` + `python3 tests/kernel-module-gate/test_kernel_archive.py`
- [ ] QEMU EDU non-IOMMU & `--iommu` guest tests (required for kernel C/adapter/DMA/lifecycle changes)
- [ ] No artificial NVIDIA software locks reintroduced; MIT clean-room only
- [ ] All commits are signed off (`git commit -s`, recommended; see CONTRIBUTING.md)
