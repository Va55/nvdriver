import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_control_lookup.py')
mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
LINEAR=b'''pub fn control_info_in(abi: abi::Abi, cmd: u32) -> Option<&'static ControlMethod> {
    let t = abi::tables(abi);
    if let Some(method) = t.methods.iter().find(|method| method.id == cmd) {
        return Some(method);
    }
    None
}
'''
INDEXED=b'''pub fn control_info_in(abi: abi::Abi, cmd: u32) -> Option<&'static ControlMethod> {
    let global = match abi {
        abi::Abi::R580 => crate::rmapi::control_lookup::first_by_id(cmd),
        abi::Abi::Gmc => t.methods.iter().find(|method| method.id == cmd),
    };
    global
}
'''
LEGACY=b'''pub fn control_info(cmd: u32) -> Option<&'static ControlMethod> {
    if let Some(method) = METHODS.iter().find(|method| method.id == cmd) {
        return Some(method);
    }
    None
}
'''
class BaselineTests(unittest.TestCase):
 def test_valid(self):
  self.assertTrue(mod.linear_baseline(LINEAR));self.assertTrue(mod.linear_baseline(LEGACY))
 def test_wrong_path(self):
  self.assertFalse(mod.linear_baseline(INDEXED));self.assertFalse(mod.linear_baseline(INDEXED+LEGACY));self.assertFalse(mod.linear_baseline(b'// t.methods.iter().find(|method| method.id == cmd)'))
 def test_comment_or_changed_shape(self):
  self.assertFalse(mod.linear_baseline(LINEAR.replace(b'    if let',b'    // if let')))

 def test_requires_exactly_one_match_in_the_target_function(self):
  for source, name in ((LINEAR, b"control_info_in"), (LEGACY, b"control_info")):
   lookup = source[source.index(b"    if let"):source.index(b"    None")]
   decoy = source.replace(name + b"(", b"unrelated(")
   without_lookup = source.replace(lookup, b"")
   duplicate_lookup = source.replace(lookup, lookup * 2)
   with self.subTest(function=name):
    self.assertFalse(mod.linear_baseline(without_lookup + decoy))
    self.assertFalse(mod.linear_baseline(duplicate_lookup))
    self.assertFalse(mod.linear_baseline(source * 2))
    self.assertTrue(mod.linear_baseline(source + decoy))
