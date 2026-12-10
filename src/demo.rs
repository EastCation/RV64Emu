use crate::board::{PCI_AHCI_CONFIG, PCI_MMIO_BASE, TEST_BASE, UART_BASE};
use crate::cpu::encoding::{branch, immediate, store, upper};

const UART: u32 = 12;

/// Build a small bare-metal guest, independent of the host architecture and toolchain.
pub(crate) fn payload(with_sata: bool) -> Vec<u8> {
    let mut code = vec![upper(0x37, UART, UART_BASE as u32)];
    print(&mut code, b"MoeRain RV64 Emu | Fangshan-Shichahai\r\n");
    if with_sata {
        probe_sata(&mut code);
    } else {
        poweroff(&mut code, true);
    }
    code.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn probe_sata(code: &mut Vec<u32>) {
    // x5 points to the DMA area; x8 is the programmed PCI BAR. Registers 6, 7, 9 are scratch.
    code.extend([
        upper(0x37, 5, 0x0810_0000),
        immediate(0x13, 5, 1, 5, 4), // 0x8100_0000, zero-extended on RV64.
        upper(0x37, 7, PCI_AHCI_CONFIG as u32),
        upper(0x37, 8, PCI_MMIO_BASE as u32),
        store(2, 7, 8, 0x24), // PCI BAR5.
        immediate(0x13, 6, 0, 0, 6),
        store(2, 7, 6, 0x04), // Enable PCI memory decoding and bus mastering.
    ]);

    word(code, 5, 0, 0x0001_0005); // Command list: one PRD, 5-dword H2D FIS.
    code.extend([immediate(0x13, 6, 0, 5, 0x500), store(2, 5, 6, 8)]);
    word(code, 5, 0x500, 0x0025_8027); // Register H2D FIS: READ DMA EXT.
    code.push(store(2, 5, 8, 0x504)); // LBA mode, LBA 0.
    word(code, 5, 0x50c, 1); // Sector count.
    code.extend([immediate(0x13, 6, 0, 5, 0x600), store(2, 5, 6, 0x580)]);
    word(code, 5, 0x58c, 511); // 512 bytes at offset 0x600.

    code.extend([
        store(2, 8, 5, 0x100), // PxCLB.
        immediate(0x13, 6, 0, 5, 0x400),
        store(2, 8, 6, 0x108), // PxFB.
    ]);
    word(code, 8, 0x118, 0x11); // Enable the FIS receiver and start the command engine.
    word(code, 8, 0x138, 1); // Issue slot 0.
    code.extend([
        immediate(0x03, 6, 6, 8, 0x120),
        immediate(0x13, 9, 0, 0, 0x50),
    ]);
    let status_branch = code.len();
    code.push(0);
    code.extend([immediate(0x03, 6, 6, 5, 4), immediate(0x13, 9, 0, 0, 512)]);
    let length_branch = code.len();
    code.push(0);

    print(code, b"SATA AHCI LBA 0:");
    for offset in 0..4 {
        print(code, b" ");
        code.extend([
            immediate(0x03, 6, 4, 5, 0x600 + offset),
            immediate(0x13, 7, 5, 6, 4),
            immediate(0x13, 6, 7, 6, 15),
            immediate(0x13, 9, 0, 0, 10),
        ]);
        for digit in [7, 6] {
            code.extend([
                branch(6, digit, 9, 8),
                immediate(0x13, digit, 0, digit, 39),
                immediate(0x13, digit, 0, digit, 48),
                store(0, UART, digit, 0),
            ]);
        }
    }
    print(code, b"\r\n");
    poweroff(code, true);

    let failure = code.len();
    for check in [status_branch, length_branch] {
        code[check] = branch(1, 6, 9, ((failure - check) * 4) as u32);
    }
    print(code, b"SATA AHCI read failed\r\n");
    poweroff(code, false);
}

fn word(code: &mut Vec<u32>, base: u32, offset: u32, value: u32) {
    constant(code, 6, value);
    code.push(store(2, base, 6, offset));
}

fn constant(code: &mut Vec<u32>, rd: u32, value: u32) {
    let high = value.wrapping_add(0x800) & 0xffff_f000;
    let low = value & 0xfff;
    if high != 0 {
        code.push(upper(0x37, rd, high));
    }
    if low != 0 || high == 0 {
        let base = if high == 0 { 0 } else { rd };
        code.push(immediate(0x13, rd, 0, base, low));
    }
}

fn print(code: &mut Vec<u32>, bytes: &[u8]) {
    for byte in bytes {
        code.push(immediate(0x13, 6, 0, 0, u32::from(*byte)));
        code.push(store(0, UART, 6, 0));
    }
}

fn poweroff(code: &mut Vec<u32>, success: bool) {
    code.push(upper(0x37, 7, TEST_BASE as u32));
    word(code, 7, 0, if success { 0x5555 } else { 0x1_3333 });
}
