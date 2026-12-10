use crate::storage::SECTOR_SIZE;

pub(crate) fn identify(
    name: &[u8],
    sectors: Option<u64>,
    sata: bool,
) -> [u8; SECTOR_SIZE as usize] {
    let mut data = [0; SECTOR_SIZE as usize];
    let mut word = |index: usize, value: u16| {
        data[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
    };
    word(0, if sectors.is_some() { 0x0040 } else { 0x85c0 });
    let mut model = [b' '; 40];
    model[..name.len()].copy_from_slice(name);
    for (index, pair) in model.chunks_exact(2).enumerate() {
        word(27 + index, u16::from_be_bytes([pair[0], pair[1]]));
    }

    word(49, 0x0200 | (u16::from(sata) << 8)); // LBA; DMA when attached to AHCI.
    word(53, if sata { 0x0006 } else { 0x0002 });
    word(64, 0x0003); // PIO modes 3 and 4.
    word(80, 1 << 8); // ATA8-ACS.
    if sata {
        word(63, 0x0007); // Multiword DMA modes 0–2.
        word(76, 1 << 1); // SATA Gen 1.
        word(88, 0x007f); // Ultra DMA modes 0–6.
    }
    if let Some(sectors) = sectors {
        let lba28 = sectors.min(0x0fff_ffff);
        word(60, lba28 as u16);
        word(61, (lba28 >> 16) as u16);
        word(83, 0x7400); // 48-bit LBA and flush cache commands.
        word(86, 0x7400);
        for index in 0..4 {
            word(100 + index, (sectors >> (16 * index)) as u16);
        }
    }
    data
}
