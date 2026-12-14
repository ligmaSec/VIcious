//! A host-only compute shader for reserving a static sampler in a pipeline.

use super::bitcode::{Attr, Term};
use super::shader::Shader;

/// A never-dispatched cs_6_6. Sample a Texture2D at heap index 0 with s0
/// and write the red channel to an RWTexture2D at index 1. The store keeps
/// the sample live. Comparison filters require a comparison sampler and
/// SampleCmpLevelZero in place of SampleLevel.
pub fn compute(comparison: bool) -> Vec<u8> {
    let mut s = Shader::new(false);
    s.threads = Some([1; 3]);
    s.samplers = 1;
    s.cmp_samplers = u64::from(comparison);
    let b = s.entry;
    let zero = s.m.i32(0);
    let one = s.m.i32(1);
    let f = s.m.f32(0);
    let fu = s.m.undef(s.t.f32);
    let iu = s.m.undef(s.t.i32);
    let src = s.heap_handle(b, zero, false, false, (2, 0x409));
    let dst = s.heap_handle(b, one, false, false, (0x1002, 0x409));
    let sampler = s.sampler_handle(b, 0);
    let (name, opcode) = if comparison {
        ("sampleCmpLevelZero.f32", 65)
    } else {
        ("sampleLevel.f32", 62)
    };
    let sample = s.op(
        b,
        name,
        Attr::ReadOnly,
        s.t.res_ret,
        opcode,
        &[src, sampler, f, f, fu, fu, iu, iu, iu, f],
    );
    let red = s.m.extract(b, sample, 0);
    let mask = s.m.i8(15);
    s.op(
        b,
        "textureStore.f32",
        Attr::NoUnwind,
        s.t.void,
        67,
        &[dst, zero, zero, iu, red, red, red, red, mask],
    );
    s.m.terminate(b, Term::Ret);
    s.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Container, DxilProgram, FourCC, ShaderKind};

    #[test]
    fn sampler_pin_container_and_binding() {
        for comparison in [false, true] {
            let bytes = compute(comparison);
            assert_eq!(bytes[4..20], crate::emit::container_digest(&bytes));
            let c = Container::parse(&bytes).unwrap();
            let part = |name| c.part(name).unwrap().data;
            assert_eq!(part(FourCC::SFI0), 0x200_0000u64.to_le_bytes());
            for name in [FourCC::ISG1, FourCC::OSG1] {
                assert_eq!(part(name), [0, 0, 0, 0, 8, 0, 0, 0]);
            }
            let program = DxilProgram::parse(part(FourCC::DXIL)).unwrap();
            assert_eq!(program.kind, ShaderKind::Compute);
            assert_eq!(program.shader_model, (6, 6));
            assert!(program.is_standard_layout());
            let ops = crate::emit::lower::dxil_names(&bytes);
            let sample = if comparison {
                "dx.op.sampleCmpLevelZero.f32"
            } else {
                "dx.op.sampleLevel.f32"
            };
            for op in [
                "dx.op.createHandleFromBinding",
                sample,
                "dx.op.textureStore.f32",
            ] {
                assert!(ops.iter().any(|name| name == op), "missing {op}");
            }
            let psv = part(FourCC::PSV0);
            let word = |n: usize| u32::from_le_bytes(psv[4 * n..4 * n + 4].try_into().unwrap());
            assert_eq!(psv[28], 5);
            assert_eq!([10, 11, 12].map(word), [1; 3]);
            // One binding, 24 bytes, sampler in space 0 at s0.
            assert_eq!(
                [13, 14, 15, 16, 17, 18, 19, 20].map(word),
                [1, 24, 1, 0, 0, 0, 14, 0]
            );
        }
    }
}
