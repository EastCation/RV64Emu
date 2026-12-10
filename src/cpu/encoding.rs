pub(super) const fn bits(value: u32, shift: u32, width: u32) -> u32 {
    (value >> shift) & ((1 << width) - 1)
}

pub(super) const fn signed(value: u64, width: u32) -> u64 {
    let shift = 64 - width;
    ((value << shift) as i64 >> shift) as u64
}

pub(crate) const fn immediate(opcode: u32, rd: u32, funct: u32, rs1: u32, value: u32) -> u32 {
    (value & 0xfff) << 20 | rs1 << 15 | funct << 12 | rd << 7 | opcode
}

pub(crate) const fn store(funct: u32, rs1: u32, rs2: u32, value: u32) -> u32 {
    bits(value, 5, 7) << 25 | rs2 << 20 | rs1 << 15 | funct << 12 | bits(value, 0, 5) << 7 | 0x23
}

pub(crate) const fn upper(opcode: u32, rd: u32, value: u32) -> u32 {
    (value & 0xffff_f000) | rd << 7 | opcode
}

const fn register(opcode: u32, rd: u32, funct: u32, rs1: u32, rs2: u32, high: u32) -> u32 {
    high << 25 | rs2 << 20 | rs1 << 15 | funct << 12 | rd << 7 | opcode
}

pub(crate) const fn branch(funct: u32, rs1: u32, rs2: u32, offset: u32) -> u32 {
    bits(offset, 12, 1) << 31
        | bits(offset, 5, 6) << 25
        | rs2 << 20
        | rs1 << 15
        | funct << 12
        | bits(offset, 1, 4) << 8
        | bits(offset, 11, 1) << 7
        | 0x63
}

const fn jump(offset: u32) -> u32 {
    bits(offset, 20, 1) << 31
        | bits(offset, 1, 10) << 21
        | bits(offset, 11, 1) << 20
        | bits(offset, 12, 8) << 12
        | 0x6f
}

// RV64C expands to the same instructions every time. Index by instruction bits so
// the table also works for self-modifying code without an invalidation path.
static COMPRESSED: [u32; 1 << 16] = {
    let mut table = [0; 1 << 16];
    let mut index = 0;
    while index < table.len() {
        if let Some(expanded) = decode_compressed(index as u16) {
            table[index] = expanded;
        }
        index += 1;
    }
    table
};

pub(super) fn expand(instruction: u16) -> Option<u32> {
    let expanded = COMPRESSED[usize::from(instruction)];
    (expanded != 0).then_some(expanded)
}

/// Expand RV64C instructions so they share the uncompressed instruction semantics.
const fn decode_compressed(instruction: u16) -> Option<u32> {
    let instruction = instruction as u32;
    let quadrant = bits(instruction, 0, 2);
    let funct = bits(instruction, 13, 3);
    let rd = bits(instruction, 7, 5);
    let rs2 = bits(instruction, 2, 5);
    let compact_rd = 8 + bits(instruction, 2, 3);
    let compact_rs1 = 8 + bits(instruction, 7, 3);
    let high = bits(instruction, 12, 1);
    let small_imm = high << 5 | rs2;
    let small_signed = signed(small_imm as u64, 6) as u32;

    let expanded = match (quadrant, funct) {
        (0, 0) => {
            // ADDI4SPN
            let offset = bits(instruction, 7, 4) << 6
                | bits(instruction, 11, 2) << 4
                | bits(instruction, 5, 1) << 3
                | bits(instruction, 6, 1) << 2;
            if offset == 0 {
                return None;
            }
            immediate(0x13, compact_rd, 0, 2, offset)
        }
        (0, 2 | 6) => {
            let offset = bits(instruction, 5, 1) << 6
                | bits(instruction, 10, 3) << 3
                | bits(instruction, 6, 1) << 2;
            if funct == 2 {
                immediate(0x03, compact_rd, 2, compact_rs1, offset)
            } else {
                store(2, compact_rs1, compact_rd, offset)
            }
        }
        (0, 1 | 3 | 5 | 7) => {
            let offset = bits(instruction, 5, 2) << 6 | bits(instruction, 10, 3) << 3;
            match funct {
                1 => immediate(0x07, compact_rd, 3, compact_rs1, offset),
                3 => immediate(0x03, compact_rd, 3, compact_rs1, offset),
                5 => float_store(compact_rs1, compact_rd, offset),
                _ => store(3, compact_rs1, compact_rd, offset),
            }
        }
        (1, 0) => immediate(0x13, rd, 0, rd, small_signed),
        (1, 1) if rd != 0 => immediate(0x1b, rd, 0, rd, small_signed),
        (1, 2) => immediate(0x13, rd, 0, 0, small_signed),
        (1, 3) if rd == 2 => {
            let offset = high << 9
                | bits(instruction, 3, 2) << 7
                | bits(instruction, 5, 1) << 6
                | bits(instruction, 2, 1) << 5
                | bits(instruction, 6, 1) << 4;
            if offset == 0 {
                return None;
            }
            immediate(0x13, 2, 0, 2, signed(offset as u64, 10) as u32)
        }
        (1, 3) if small_imm != 0 => upper(0x37, rd, small_signed << 12),
        (1, 4) => match bits(instruction, 10, 2) {
            0 => immediate(0x13, compact_rs1, 5, compact_rs1, small_imm),
            1 => immediate(0x13, compact_rs1, 5, compact_rs1, small_imm | 0x400),
            2 => immediate(0x13, compact_rs1, 7, compact_rs1, small_signed),
            _ => {
                let (opcode, funct, special) = match (high, bits(instruction, 5, 2)) {
                    (0, 0) => (0x33, 0, 0x20),
                    (0, 1) => (0x33, 4, 0),
                    (0, 2) => (0x33, 6, 0),
                    (0, 3) => (0x33, 7, 0),
                    (1, 0) => (0x3b, 0, 0x20),
                    (1, 1) => (0x3b, 0, 0),
                    _ => return None,
                };
                register(opcode, compact_rs1, funct, compact_rs1, compact_rd, special)
            }
        },
        (1, 5) => {
            let offset = high << 11
                | bits(instruction, 8, 1) << 10
                | bits(instruction, 9, 2) << 8
                | bits(instruction, 6, 1) << 7
                | bits(instruction, 7, 1) << 6
                | bits(instruction, 2, 1) << 5
                | bits(instruction, 11, 1) << 4
                | bits(instruction, 3, 3) << 1;
            jump(signed(offset as u64, 12) as u32)
        }
        (1, 6 | 7) => {
            let offset = high << 8
                | bits(instruction, 5, 2) << 6
                | bits(instruction, 2, 1) << 5
                | bits(instruction, 10, 2) << 3
                | bits(instruction, 3, 2) << 1;
            branch(funct - 6, compact_rs1, 0, signed(offset as u64, 9) as u32)
        }
        (2, 0) => immediate(0x13, rd, 1, rd, small_imm),
        (2, 2) if rd != 0 => {
            let offset = bits(instruction, 2, 2) << 6 | high << 5 | bits(instruction, 4, 3) << 2;
            immediate(0x03, rd, 2, 2, offset)
        }
        (2, 1 | 3) if funct == 1 || rd != 0 => {
            let offset = bits(instruction, 2, 3) << 6 | high << 5 | bits(instruction, 5, 2) << 3;
            let opcode = if funct == 1 { 0x07 } else { 0x03 };
            immediate(opcode, rd, 3, 2, offset)
        }
        (2, 4) => match (high, rs2, rd) {
            (0, 0, 0) => return None,
            (0, 0, _) => immediate(0x67, 0, 0, rd, 0),
            (0, _, _) => register(0x33, rd, 0, 0, rs2, 0),
            (1, 0, 0) => 0x0010_0073,
            (1, 0, _) => immediate(0x67, 1, 0, rd, 0),
            _ => register(0x33, rd, 0, rd, rs2, 0),
        },
        (2, 6) => {
            let offset = bits(instruction, 7, 2) << 6 | bits(instruction, 9, 4) << 2;
            store(2, 2, rs2, offset)
        }
        (2, 5 | 7) => {
            let offset = bits(instruction, 7, 3) << 6 | bits(instruction, 10, 3) << 3;
            if funct == 5 {
                float_store(2, rs2, offset)
            } else {
                store(3, 2, rs2, offset)
            }
        }
        _ => return None,
    };
    Some(expanded)
}

const fn float_store(rs1: u32, rs2: u32, offset: u32) -> u32 {
    (store(3, rs1, rs2, offset) & !0x7f) | 0x27
}
