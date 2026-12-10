use std::cmp::Ordering;
use std::io::Write;

use era2m_softfloat::{
    F32Traits, F64Traits, FPState, Float, FloatBitsType, FloatClass, FloatTraits, RoundingMode,
    Sign, StatusFlags,
};

use crate::board::Bus;
use crate::memory::Width;

use super::Cpu;
use super::control::{MSTATUS, STATUS_FS, Trap};
use super::encoding::{bits, signed};

pub(super) const FFLAGS: usize = 0x001;
pub(super) const FRM: usize = 0x002;
pub(super) const FCSR: usize = 0x003;
pub(super) const FFLAGS_MASK: u64 = 0x1f;

const NAN_BOX: u64 = 0xffff_ffff_0000_0000;

impl Cpu {
    pub(super) fn floating_memory(
        &mut self,
        bus: &Bus<impl Write + Send>,
        instruction: u32,
        illegal: Trap,
    ) -> Result<(), Trap> {
        self.require_fp(illegal)?;
        let width = match bits(instruction, 12, 3) {
            2 => Width::Word,
            3 => Width::Double,
            _ => return Err(illegal),
        };
        let base = self.registers[bits(instruction, 15, 5) as usize];
        if instruction & 0x7f == 0x07 {
            let address = base.wrapping_add(signed(u64::from(instruction >> 20), 12));
            let value = self.load(bus, address, width)?;
            let rd = bits(instruction, 7, 5) as usize;
            self.write_fp(rd, value, width == Width::Word);
        } else {
            let offset = bits(instruction, 25, 7) << 5 | bits(instruction, 7, 5);
            let address = base.wrapping_add(signed(u64::from(offset), 12));
            self.store(
                bus,
                address,
                width,
                self.floating[bits(instruction, 20, 5) as usize],
            )?;
        }
        Ok(())
    }

    pub(super) fn floating_op(
        &mut self,
        instruction: u32,
        illegal: Trap,
    ) -> Result<Option<u64>, Trap> {
        self.require_fp(illegal)?;
        match bits(instruction, 25, 2) {
            0 => self.execute_float::<F32Traits>(instruction, illegal),
            1 => self.execute_float::<F64Traits>(instruction, illegal),
            _ => Err(illegal),
        }
    }

    fn execute_float<T: FloatTraits>(
        &mut self,
        instruction: u32,
        illegal: Trap,
    ) -> Result<Option<u64>, Trap> {
        let opcode = instruction & 0x7f;
        let rd = bits(instruction, 7, 5) as usize;
        let funct = bits(instruction, 12, 3);
        let rs1 = bits(instruction, 15, 5) as usize;
        let rs2 = bits(instruction, 20, 5) as usize;
        let op = instruction >> 27;
        let left = self.read_fp::<T>(rs1);
        let right = self.read_fp::<T>(rs2);
        let single = T::EXP_BITS == F32Traits::EXP_BITS;
        let mut state = FPState::default();
        if opcode != 0x53 || matches!(op, 0..=3 | 8 | 11 | 24 | 26) {
            state.rounding_mode = self.rounding_mode(funct).ok_or(illegal)?;
        }

        let result = if opcode != 0x53 {
            let addend = self.read_fp::<T>(op as usize);
            let left = if matches!(opcode, 0x4b | 0x4f) {
                left.neg()
            } else {
                left
            };
            let addend = if matches!(opcode, 0x47 | 0x4f) {
                addend.neg()
            } else {
                addend
            };
            left.fused_mul_add(&right, &addend, None, Some(&mut state))
        } else {
            match op {
                0 => left.add(&right, None, Some(&mut state)),
                1 => left.sub(&right, None, Some(&mut state)),
                2 => left.mul(&right, None, Some(&mut state)),
                3 => left.div(&right, None, Some(&mut state)),
                4 => copy_sign(left, right, funct).ok_or(illegal)?,
                5 if funct <= 1 => min_max(left, right, funct == 1, &mut state),
                8 if single && rs2 == 1 => self
                    .read_fp::<F64Traits>(rs1)
                    .convert_to_float(None, Some(&mut state)),
                8 if !single && rs2 == 0 => self
                    .read_fp::<F32Traits>(rs1)
                    .convert_to_float(None, Some(&mut state)),
                11 if rs2 == 0 => left.sqrt(None, Some(&mut state)),
                20 if funct <= 2 => {
                    let value = compare(left, right, funct, &mut state);
                    self.accrue_flags(state.status_flags);
                    return Ok(Some(u64::from(value)));
                }
                24 if rs2 <= 3 => {
                    let value = to_integer(left, rs2, &mut state);
                    self.accrue_flags(state.status_flags);
                    return Ok(Some(value));
                }
                26 => {
                    let integer = self.registers[rs1];
                    let state = Some(&mut state);
                    match rs2 {
                        0 => Float::<T>::from_i32(integer as i32, None, state),
                        1 => Float::<T>::from_u32(integer as u32, None, state),
                        2 => Float::<T>::from_i64(integer as i64, None, state),
                        3 => Float::<T>::from_u64(integer, None, state),
                        _ => return Err(illegal),
                    }
                }
                28 if rs2 == 0 && funct == 0 => {
                    let raw = self.floating[rs1];
                    return Ok(Some(if single { signed(raw, 32) } else { raw }));
                }
                28 if rs2 == 0 && funct == 1 => return Ok(Some(class_mask(left.class()))),
                30 if rs2 == 0 && funct == 0 => {
                    self.write_fp(rd, self.registers[rs1], single);
                    return Ok(None);
                }
                _ => return Err(illegal),
            }
        };
        self.accrue_flags(state.status_flags);
        self.write_fp(rd, result.bits().to_u64(), single);
        Ok(None)
    }

    fn require_fp(&self, illegal: Trap) -> Result<(), Trap> {
        if self.csrs[MSTATUS] & STATUS_FS == 0 {
            Err(illegal)
        } else {
            Ok(())
        }
    }

    fn read_fp<T: FloatTraits>(&self, register: usize) -> Float<T> {
        let value = self.floating[register];
        if T::EXP_BITS == F32Traits::EXP_BITS && value & NAN_BOX != NAN_BOX {
            Float::<T>::quiet_nan()
        } else {
            Float::<T>::from_bits(T::Bits::from_u64(value))
        }
    }

    fn write_fp(&mut self, register: usize, value: u64, single: bool) {
        self.floating[register] = if single { NAN_BOX | value } else { value };
        self.csrs[MSTATUS] |= STATUS_FS;
    }

    fn rounding_mode(&self, operand: u32) -> Option<RoundingMode> {
        let mode = if operand == 7 {
            (self.csrs[FCSR] >> 5) as u32
        } else {
            operand
        };
        Some(match mode {
            0 => RoundingMode::TiesToEven,
            1 => RoundingMode::TowardZero,
            2 => RoundingMode::TowardNegative,
            3 => RoundingMode::TowardPositive,
            4 => RoundingMode::TiesToAway,
            _ => return None,
        })
    }

    fn accrue_flags(&mut self, flags: StatusFlags) {
        let mut fflags = 0;
        for (bit, flag) in [
            StatusFlags::INEXACT,
            StatusFlags::UNDERFLOW,
            StatusFlags::OVERFLOW,
            StatusFlags::DIVISION_BY_ZERO,
            StatusFlags::INVALID_OPERATION,
        ]
        .into_iter()
        .enumerate()
        {
            fflags |= u64::from(flags.contains(flag)) << bit;
        }
        if fflags != 0 {
            self.csrs[FCSR] |= fflags;
            self.csrs[MSTATUS] |= STATUS_FS;
        }
    }
}

fn copy_sign<T: FloatTraits>(left: Float<T>, right: Float<T>, funct: u32) -> Option<Float<T>> {
    let left = left.bits().to_u64();
    let right = right.bits().to_u64();
    let sign_bit = 1 << (T::EXP_BITS + T::MANT_BITS);
    let sign = match funct {
        0 => right,
        1 => !right,
        2 => left ^ right,
        _ => return None,
    };
    Some(Float::from_bits(T::Bits::from_u64(
        (left & !sign_bit) | (sign & sign_bit),
    )))
}

fn min_max<T: FloatTraits>(
    left: Float<T>,
    right: Float<T>,
    max: bool,
    state: &mut FPState,
) -> Float<T> {
    match left.compare_quiet(&right, Some(state)) {
        Some(Ordering::Less) => {
            if max {
                right
            } else {
                left
            }
        }
        Some(Ordering::Greater) => {
            if max {
                left
            } else {
                right
            }
        }
        Some(Ordering::Equal) if left.is_zero() && right.is_zero() => {
            let negative = if max {
                left.is_negative_zero() && right.is_negative_zero()
            } else {
                left.is_negative_zero() || right.is_negative_zero()
            };
            Float::zero(negative)
        }
        Some(Ordering::Equal) => left,
        None if !left.is_nan() => left,
        None if !right.is_nan() => right,
        None => Float::quiet_nan(),
    }
}

fn compare<T: FloatTraits>(
    left: Float<T>,
    right: Float<T>,
    funct: u32,
    state: &mut FPState,
) -> bool {
    if funct == 2 {
        return left.compare_quiet(&right, Some(state)) == Some(Ordering::Equal);
    }
    let order = left.compare_signaling(&right, Some(state));
    order == Some(Ordering::Less) || (funct == 0 && order == Some(Ordering::Equal))
}

fn to_integer<T: FloatTraits>(value: Float<T>, format: usize, state: &mut FPState) -> u64 {
    let negative = value.sign() == Sign::Negative && !value.is_nan();
    match format {
        0 => value
            .to_i32(true, None, Some(state))
            .unwrap_or(if negative { i32::MIN } else { i32::MAX }) as i64 as u64,
        1 => value
            .to_u32(true, None, Some(state))
            .unwrap_or(if negative { 0 } else { u32::MAX }) as i32 as i64 as u64,
        2 => value
            .to_i64(true, None, Some(state))
            .unwrap_or(if negative { i64::MIN } else { i64::MAX }) as u64,
        3 => value
            .to_u64(true, None, Some(state))
            .unwrap_or(if negative { 0 } else { u64::MAX }),
        _ => unreachable!("validated floating-point conversion format"),
    }
}

fn class_mask(class: FloatClass) -> u64 {
    1 << match class {
        FloatClass::NegativeInfinity => 0,
        FloatClass::NegativeNormal => 1,
        FloatClass::NegativeSubnormal => 2,
        FloatClass::NegativeZero => 3,
        FloatClass::PositiveZero => 4,
        FloatClass::PositiveSubnormal => 5,
        FloatClass::PositiveNormal => 6,
        FloatClass::PositiveInfinity => 7,
        FloatClass::SignalingNaN => 8,
        FloatClass::QuietNaN => 9,
    }
}
