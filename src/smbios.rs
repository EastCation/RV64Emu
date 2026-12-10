use crate::board::BOARD_NAME;

const VENDOR: &str = "MoeRain";
const CHASSIS_HANDLE: u16 = 3;
const HEADER_SIZE: usize = 4;
const ANCHOR_SIZE: usize = 24;

pub(crate) struct Smbios {
    pub(crate) anchor: [u8; ANCHOR_SIZE],
    pub(crate) tables: Vec<u8>,
}

impl Smbios {
    pub(crate) fn new(cpu_name: &str, cores: u8, threads: u8) -> Self {
        let mut tables = Vec::new();

        let mut system = [0; 0x1b - HEADER_SIZE];
        system[..2].copy_from_slice(&[1, 2]); // Manufacturer and product name.
        system[0x18 - HEADER_SIZE] = 0x06; // Power switch.
        add_record(&mut tables, 1, 1, &system, &[VENDOR, BOARD_NAME]);

        let mut board = [0; 0x0f - HEADER_SIZE];
        board[..2].copy_from_slice(&[1, 2]);
        board[0x09 - HEADER_SIZE] = 1; // Hosting board.
        board[0x0b - HEADER_SIZE..0x0d - HEADER_SIZE]
            .copy_from_slice(&CHASSIS_HANDLE.to_le_bytes());
        board[0x0d - HEADER_SIZE] = 0x0a; // Motherboard.
        add_record(&mut tables, 2, 2, &board, &[VENDOR, BOARD_NAME]);

        let mut chassis = [0; 0x16 - HEADER_SIZE];
        chassis[..2].copy_from_slice(&[1, 3]); // Manufacturer and desktop chassis.
        chassis[0x09 - HEADER_SIZE..0x0d - HEADER_SIZE].fill(2); // Unknown states.
        add_record(&mut tables, 3, CHASSIS_HANDLE, &chassis, &[VENDOR]);

        let mut cpu = [0; 0x30 - HEADER_SIZE];
        cpu[..4].copy_from_slice(&[1, 3, 0xfe, 2]); // Socket, CPU, extended family, manufacturer.
        cpu[0x10 - HEADER_SIZE] = 3; // Processor version string.
        cpu[0x18 - HEADER_SIZE..0x1a - HEADER_SIZE].copy_from_slice(&[0x41, 0x06]); // Enabled, no upgrade.
        cpu[0x1a - HEADER_SIZE..0x20 - HEADER_SIZE].fill(0xff); // No cache records.
        // Core count, enabled core count and thread count.
        cpu[0x23 - HEADER_SIZE..0x26 - HEADER_SIZE]
            .copy_from_slice(&[cores.max(1), cores.max(1), threads.max(1)]);
        cpu[0x26 - HEADER_SIZE] = 1 << 2; // 64-bit capable.
        cpu[0x28 - HEADER_SIZE..0x2a - HEADER_SIZE].copy_from_slice(&0x0201_u16.to_le_bytes()); // RISC-V RV64.
        add_record(&mut tables, 4, 4, &cpu, &["CPU 0", VENDOR, cpu_name]);

        // EDK II supplies Type 0 from its own firmware metadata.
        add_record(&mut tables, 127, 0xffff, &[], &[]);

        let mut anchor = [0; ANCHOR_SIZE];
        anchor[..5].copy_from_slice(b"_SM3_");
        anchor[6..11].copy_from_slice(&[ANCHOR_SIZE as u8, 3, 3, 0, 1]);
        // EDK II allocates the final SMBIOS table and sets its physical address.
        anchor[12..16].copy_from_slice(&(tables.len() as u32).to_le_bytes());
        anchor[5] = 0_u8.wrapping_sub(anchor.iter().copied().fold(0, u8::wrapping_add));
        Self { anchor, tables }
    }
}

fn add_record(table: &mut Vec<u8>, kind: u8, handle: u16, fields: &[u8], strings: &[&str]) {
    table.extend_from_slice(&[kind, (HEADER_SIZE + fields.len()) as u8]);
    table.extend_from_slice(&handle.to_le_bytes());
    table.extend_from_slice(fields);
    for string in strings {
        table.extend_from_slice(string.as_bytes());
        table.push(0);
    }
    if strings.is_empty() {
        table.push(0);
    }
    table.push(0);
}
