//! A fixed Valhall v10 program. No user code or user-supplied addresses.
use super::{BootError, ContiguousArray, DeviceDma, DmaDirection, PAGE, table};

const CODE: u64 = 0x12000;
const DESC: u64 = 0x13000;
const SOURCE: u64 = 0x14000;
const DEST: u64 = 0x15000;
const FENCE: usize = 0x800;
pub(super) const PROBE_UNIFORMS: u32 = DESC as u32 + 128;
pub(in crate::firmware) const PIXELS: usize = 256;

// Each lane converts four pixels to the display's XRGB8888 representation.
// R60 holds the global invocation ID X. Push uniforms supply two 64-bit
// addresses and a 24-bit color mask. Assembled with the Mesa 25.2.7
// Valhall assembler. The last instruction terminates the invocation.
const XRGB: [u64; 9] = [
    0x01a3_c000_2047_3c80, // SHADDX.u64 r0, u0, r60.w0, shift:0x4
    0x0860_84f8_3800_0040, // LOAD.i128.unsigned.slot0.wait0 @r4:r5:r6:r7, ^r0, offset:0
    0x0091_c800_0000_0084, // MOV.i32 r8, u4
    0x00b4_c401_1008_c044, // LSHIFT_AND.i32 r4, ^r4, 0x0.b00, r8
    0x00b4_c501_1008_c045, // LSHIFT_AND.i32 r5, ^r5, 0x0.b00, r8
    0x00b4_c601_1008_c046, // LSHIFT_AND.i32 r6, ^r6, 0x0.b00, r8
    0x00b4_c701_1048_c047, // LSHIFT_AND.i32 r7, ^r7, 0x0.b00, ^r8
    0x01a3_c000_2047_7c82, // SHADDX.u64 r0, u2, ^r60.w0, shift:0x4
    0x7861_4408_3800_0040, // STORE.i128.slot0.end @r4:r5:r6:r7, ^r0, offset:0
];

pub(super) struct Compute {
    code: ContiguousArray<u64>,
    descriptors: ContiguousArray<u64>,
    source: ContiguousArray<u64>,
    output: ContiguousArray<u32>,
}

impl Compute {
    pub(super) fn new(dma: &DeviceDma) -> Result<Self, BootError> {
        let mut code = table(dma)?;
        let mut descriptors = table(dma)?;
        let source = table(dma)?;
        let output = dma
            .contiguous_array_zero_with_align::<u32>(PAGE / 4, PAGE, DmaDirection::Bidirectional)
            .map_err(BootError::Dma)?;
        for (index, word) in XRGB.into_iter().enumerate() {
            code.set_cpu(index, word);
        }
        // SPD: shader descriptor type 8, compute stage, 64 registers,
        // preload R60. TSD at +64 needs no TLS or workgroup memory.
        descriptors.set_cpu(0, (1 << 44) | 0x18);
        descriptors.set_cpu(1, CODE);
        descriptors.set_cpu(8, 31 << 32);
        descriptors.set_cpu(16, SOURCE);
        descriptors.set_cpu(17, DEST);
        descriptors.set_cpu(18, 0x00ff_ffff);
        Ok(Self {
            code,
            descriptors,
            source,
            output,
        })
    }

    pub(super) fn map(&self, leaf: &mut ContiguousArray<u64>) {
        const XN: u64 = 1 << 54;
        const READ: u64 = 0x4c3 | (5 << 2);
        for (va, buf, flags) in [
            (CODE, &self.code, READ),
            (DESC, &self.descriptors, READ | XN),
            (SOURCE, &self.source, READ | XN),
        ] {
            leaf.set_cpu((va >> 12) as usize, buf.dma_addr().as_u64() | flags);
            buf.prepare_for_device(0..PAGE);
        }
        leaf.set_cpu(
            (DEST >> 12) as usize,
            self.output.dma_addr().as_u64() | 0x443 | (5 << 2) | XN,
        );
        self.output.prepare_for_device(0..PAGE);
    }

    pub(super) fn seed(&mut self, pass: u32) {
        self.source.complete_for_cpu(0..PIXELS * 4);
        for i in 0..PIXELS / 2 {
            self.source.set_cpu(
                i,
                u64::from(pattern(i * 2, pass)) | (u64::from(pattern(i * 2 + 1, pass)) << 32),
            );
        }
        self.source.prepare_for_device(0..PIXELS * 4);
    }

    pub(super) fn completed(&self, fence: u32) -> bool {
        self.output.complete_for_cpu(FENCE..FENCE + 8);
        let done = self.output.read_cpu(FENCE / 4) == Some(fence)
            && self.output.read_cpu(FENCE / 4 + 1) == Some(0);
        self.output.prepare_for_device(FENCE..FENCE + 8);
        done
    }

    pub(super) fn verify(&self, pass: u32, fence: u32) -> Result<(), BootError> {
        self.output.complete_for_cpu(0..PAGE);
        for i in 0..PAGE / 4 {
            let expected = if i < PIXELS {
                pattern(i, pass) & 0x00ff_ffff
            } else if i == FENCE / 4 {
                fence
            } else {
                0
            };
            let actual = self.output.read_cpu(i).ok_or(BootError::Image)?;
            if actual != expected {
                return Err(BootError::Pixel {
                    i,
                    expected,
                    actual,
                });
            }
        }
        self.output.prepare_for_device(0..PAGE);
        Ok(())
    }
}

fn pattern(i: usize, pass: u32) -> u32 {
    0xff00_0000 | ((i as u32 * 0x010101) ^ 0x00a5_5a18 ^ (pass * 0x010203))
}

const fn mov32(reg: u64, val: u32) -> u64 {
    (2 << 56) | (reg << 48) | val as u64
}

const fn mov48(reg: u64, val: u64) -> u64 {
    (1 << 56) | (reg << 48) | val
}

// A compute task uses staging registers 0..39. The final SYNC_SET32
// propagates iteration errors into the adjacent status word.
pub(super) fn dispatch(uniforms: u32, groups: u32, fence: u32) -> [u64; 24] {
    [
        (0x22 << 56) | 1, // Request compute resources.
        (0x17 << 56) | 2, // Endpoint scoreboard 2, other 0.
        mov48(0, 0),      // No resource table.
        mov32(8, uniforms),
        mov32(9, 3 << 24), // Three 64-bit push uniforms.
        mov48(16, DESC),
        mov48(24, DESC + 64),
        mov32(32, 0),
        mov32(33, 63), // Workgroup 64 x 1 x 1.
        mov32(34, 0),
        mov32(35, 0),
        mov32(36, 0),
        mov32(37, groups),
        mov32(38, 1),
        mov32(39, 1),
        (4 << 56) | 1, // RUN_COMPUTE, increment X by one.
        (3 << 56) | (0xff << 16),
        mov32(74, 0),
        (0x24 << 56) | (74 << 40) | 0x211, // Clean L2 and LSC, invalidate others.
        (3 << 56) | (1 << 16),
        mov48(0, DEST + FENCE as u64),
        mov32(2, fence),
        (0x26 << 56) | (2 << 32) | 1,
        (3 << 56) | (1 << 16),
    ]
}
