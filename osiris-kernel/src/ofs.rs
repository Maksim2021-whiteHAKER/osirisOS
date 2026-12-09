// ============================================================
// ofs.rs - парсер ОФС (Осирис Файловая Система) поверх ata.rs,
// этап 16b. Формат - точная копия mkofs.py:
//
//   суперблок LBA 256 (1 сектор). ВАЖНО: mkofs упаковывает
//   struct '<' БЕЗ выравнивания, поля на байтовых смещениях:
//     магия "OFS1" @0 (4 байта), версия u8 @4,
//     размер блока u32 @5, LBA данных u32 @9, всего блоков u32 @13,
//     записей таблицы u32 @17, метка 16s @21..37, остальное - нули
//   битовая карта LBA 257..264 (8 секторов): бит на блок,
//     1 = занят, старший бит в байте первым (бит 0 = 0x80)
//   таблица LBA 265..280 (16 секторов): 128 записей по 64 байта:
//     имя 48s (UTF-8, до 47 байт + \0), размер u32,
//     стартовый блок u32, флаги u8 (1 = файл), 7x паддинг
//   данные LBA 281..: файлы лежат ПОДРЯД, без цепочек;
//     блок N файла = LBA данных + N
//
// Буферы статические (~13 КБ .bss): парсер не зависит от кучи.
// Доступ к диску - через crate::ata (в host-тесте - фейковый
// контроллер с настоящим образом от mkofs.py).
// ============================================================

use crate::ata;

// --- раскладка ОФС (фиксирована mkofs.py) ---

const SUPER_LBA: u32 = 256;
const BITMAP_LBA: u32 = 257;
const BITMAP_SECT: u32 = 8;
const TABLE_LBA: u32 = 265;
const TABLE_SECT: u32 = 16;
pub const TABLE_ENTRIES: usize = 128;
pub const FLAG_FILE: u8 = 1;

const MAGIC: u32 = 0x3153464F; // "OFS1" LE
const VERSION: u8 = 1;
const BLOCK_SIZE: u32 = 512;

// --- буферы метаданных (заполняются ofs_init) ---

static mut SUPER_BUF: [u16; 256] = [0; 256]; // 512 байт
static mut BITMAP_BUF: [u16; 2048] = [0; 2048]; // 4096 байт
static mut TABLE_BUF: [u16; 4096] = [0; 4096]; // 8192 байт
static mut DATA_START: u32 = 0; // LBA области данных (из суперблока)

// --- инициализация ---

/// Читает суперблок, битовую карту и таблицу с диска; проверяет
/// магию, версию и размер блока. true = ОФС готова к разбору.
pub fn ofs_init() -> bool {
    unsafe {
        if !ata::ata_read_sectors(SUPER_LBA, 1, core::ptr::addr_of_mut!(SUPER_BUF) as *mut u8) {
            return false;
        }
        if !ata::ata_read_sectors(
            BITMAP_LBA,
            BITMAP_SECT as u8,
            core::ptr::addr_of_mut!(BITMAP_BUF) as *mut u8,
        ) {
            return false;
        }
        if !ata::ata_read_sectors(
            TABLE_LBA,
            TABLE_SECT as u8,
            core::ptr::addr_of_mut!(TABLE_BUF) as *mut u8,
        ) {
            return false;
        }
        if super_magic() != MAGIC || super_version() != VERSION || super_block_size() != BLOCK_SIZE {
            return false;
        }
        DATA_START = super_data_lba();
        true
    }
}

// --- суперблок (упаковка '<' БЕЗ выравнивания: байт-точный доступ) ---

fn super_byte(off: usize) -> u8 {
    unsafe {
        let w = SUPER_BUF[off >> 1];
        if off & 1 == 0 { (w & 0xFF) as u8 } else { (w >> 8) as u8 }
    }
}

fn super_u32(off: usize) -> u32 {
    super_byte(off) as u32
        | ((super_byte(off + 1) as u32) << 8)
        | ((super_byte(off + 2) as u32) << 16)
        | ((super_byte(off + 3) as u32) << 24)
}

pub fn super_magic() -> u32 {
    super_u32(0)
}

pub fn super_version() -> u8 {
    super_byte(4)
}

pub fn super_block_size() -> u32 {
    super_u32(5)
}

pub fn super_data_lba() -> u32 {
    super_u32(9)
}

pub fn super_total_blocks() -> u32 {
    super_u32(13)
}

pub fn super_table_entries() -> u32 {
    super_u32(17)
}

// --- таблица файлов: запись i (64 байта, слово-база i*32) ---

pub fn entry_flags(i: usize) -> u8 {
    unsafe { (TABLE_BUF[i * 32 + 28] & 0xFF) as u8 }
}

pub fn entry_size(i: usize) -> u32 {
    unsafe { (TABLE_BUF[i * 32 + 24] as u32) | ((TABLE_BUF[i * 32 + 25] as u32) << 16) }
}

pub fn entry_start(i: usize) -> u32 {
    unsafe { (TABLE_BUF[i * 32 + 26] as u32) | ((TABLE_BUF[i * 32 + 27] as u32) << 16) }
}

/// Имя записи i (UTF-8) в out (48 байт); возвращает длину до \0.
/// mkofs хранит до 47 байт имени и всегда дописывает \0.
pub fn entry_name(i: usize, out: &mut [u8; 48]) -> usize {
    unsafe {
        let mut n = 0usize;
        for w in 0..24usize {
            let v = TABLE_BUF[i * 32 + w];
            for b in [(v & 0xFF) as u8, (v >> 8) as u8] {
                if n >= 48 {
                    return 48;
                }
                out[n] = b;
                if b == 0 {
                    return n;
                }
                n += 1;
            }
        }
        48 // имя без \0 на всех 48 байтах (mkofs такого не пишет)
    }
}

// --- битовая карта ---

/// Бит блока: 1 = занят. Биты идут от старшего бита байта
/// (mkofs: bm[b>>3] |= 0x80 >> (b & 7)).
pub fn bitmap_bit(block: u32) -> u8 {
    unsafe {
        let b = block as usize;
        let word = BITMAP_BUF[b >> 4]; // байт = b>>3, слово = байт/2
        let byte = if (b >> 3) & 1 == 0 {
            (word & 0xFF) as u8
        } else {
            (word >> 8) as u8
        };
        let mask = 0x80u8 >> ((b & 7) as u8);
        if byte & mask != 0 { 1 } else { 0 }
    }
}

/// Число занятых блоков (сумма единичных битов карты).
pub fn bitmap_used() -> u32 {
    unsafe {
        let mut used = 0u32;
        for w in 0..2048usize {
            used += BITMAP_BUF[w].count_ones();
        }
        used
    }
}

// --- чтение файла ---

/// Читает файл (стартовый блок, размер) в buf. buf_len должен
/// вмещать размер, округлённый вверх до сектора. Одно чтение -
/// до 255 секторов (файлы больше 127 КБ - частями).
/// size == 0 (пустой файл) возвращает true, чтения нет.
pub unsafe fn ofs_read_file(start_block: u32, size: u32, buf: *mut u8, buf_len: usize) -> bool {
    unsafe {
        if size == 0 {
            return true;
        }
        let sectors = ((size + 511) / 512) as usize;
        if sectors > 255 || sectors * 512 > buf_len {
            return false;
        }
        ata::ata_read_sectors(DATA_START + start_block, sectors as u8, buf)
    }
}

// ---------- показ: UTF-8 -> CP866 ----------

/// Символ Unicode -> байт CP866 (шрифт VGA). '?' если не мапится.
/// Кириллица: U+0410..U+044F -> 0x80..0xAF (А..п), 0xE0..0xEF (р..я),
/// Ё/ё -> 0xF0/0xF1.
pub fn uni_to_cp866(cp: u16) -> u8 {
    match cp {
        0x0401 => 0xF0, // Ё
        0x0451 => 0xF1, // ё
        0x0410..=0x041F => (0x80 + (cp - 0x0410)) as u8, // А..П
        0x0420..=0x042F => (0x90 + (cp - 0x0420)) as u8, // Р..Я
        0x0430..=0x043F => (0xA0 + (cp - 0x0430)) as u8, // а..п
        0x0440..=0x044F => (0xE0 + (cp - 0x0440)) as u8, // р..я
        _ => b'?',
    }
}

/// UTF-8 -> CP866 (имена и тексты ОФС показываются VGA-шрифтом
/// CP866). Возвращает длину результата (<= out.len()); битые
/// последовательности дают '?'.
pub fn utf8_to_cp866(src: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < src.len() {
        let b = src[i];
        if b < 0x80 {
            if n < out.len() {
                out[n] = b;
            }
            n += 1;
            i += 1;
        } else if b & 0xE0 == 0xC0 && i + 1 < src.len() && src[i + 1] & 0xC0 == 0x80 {
            // 2-байтовая последовательность (вся кириллица здесь)
            let cp = (((b & 0x1F) as u16) << 6) | ((src[i + 1] & 0x3F) as u16);
            if n < out.len() {
                out[n] = uni_to_cp866(cp);
            }
            n += 1;
            i += 2;
        } else {
            if n < out.len() {
                out[n] = b'?';
            }
            n += 1;
            i += 1;
        }
    }
    n
}
