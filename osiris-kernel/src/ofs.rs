// ============================================================
// ofs.rs - парсер ОФС (Осирис Файловая Система) поверх ata.rs,
// этапы 16b (чтение) + 16d (сохранение/удаление). Формат - точная
// копия mkofs.py:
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
//   данные LBA 281..: файлы лежат ПОДРЯД (без цепочек!),
//     блок N файла = LBA данных + N
//
// 17c-восстановление: модуль собран из 16b-базы + контрактов 16c/16d
// (вызовы в main.rs/user.rs и тесты tests_16d: save растёт блоками
// подряд, хвост сектора пишется нулями, delete возвращает диск к
// исходному). Буферы статические (~13 КБ .bss): парсер не зависит
// от кучи. Доступ к диску - через crate::ata.
// ============================================================

use crate::ata;
use alloc::vec::Vec;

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

/// Первый свободный блок данных (бит карты 0); None = диск полон.
pub fn bitmap_first_free() -> Option<u32> {
    let total = super_total_blocks();
    for b in 0..total {
        if bitmap_bit(b) == 0 {
            return Some(b);
        }
    }
    None
}

unsafe fn bitmap_set_bit(block: u32) {
    unsafe {
        let b = block as usize;
        let w = b >> 4;
        let mask = 0x80u16 >> ((b & 7) as u16);
        if (b >> 3) & 1 == 0 {
            BITMAP_BUF[w] |= mask;
        } else {
            BITMAP_BUF[w] |= mask << 8;
        }
    }
}

unsafe fn bitmap_clear_bit(block: u32) {
    unsafe {
        let b = block as usize;
        let w = b >> 4;
        let mask = 0x80u16 >> ((b & 7) as u16);
        if (b >> 3) & 1 == 0 {
            BITMAP_BUF[w] &= !mask;
        } else {
            BITMAP_BUF[w] &= !(mask << 8);
        }
    }
}

/// Записывает карту и таблицу обратно на диск (после save/delete).
unsafe fn meta_writeback() -> bool {
    unsafe {
        if !ata::ata_write_sectors(
            BITMAP_LBA,
            BITMAP_SECT as u8,
            core::ptr::addr_of!(BITMAP_BUF) as *const u8,
        ) {
            return false;
        }
        ata::ata_write_sectors(
            TABLE_LBA,
            TABLE_SECT as u8,
            core::ptr::addr_of!(TABLE_BUF) as *const u8,
        )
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

// --- поиск и модификация (16c/16d) ---

/// Находит файл по имени (UTF-8, точное сравнение) -> индекс записи.
pub fn ofs_find(name: &[u8]) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    for i in 0..TABLE_ENTRIES {
        if entry_flags(i) != FLAG_FILE {
            continue;
        }
        let mut nm = [0u8; 48];
        let len = entry_name(i, &mut nm);
        if len == name.len() && &nm[..len] == name {
            return Some(i);
        }
    }
    None
}

/// Запись i в буфере таблицы: имя (UTF-8+\0), размер, старт, флаг 1.
unsafe fn table_set_entry(i: usize, name: &[u8], size: u32, start: u32) {
    unsafe {
        for w in 0..32usize {
            TABLE_BUF[i * 32 + w] = 0;
        }
        for (w, pair) in name.chunks(2).enumerate() {
            let lo = pair[0] as u16;
            let hi = if pair.len() > 1 { (pair[1] as u16) << 8 } else { 0 };
            TABLE_BUF[i * 32 + w] = lo | hi;
        }
        // \0 за именем: если длина нечётная, терминатор встаёт в
        // старший байт последнего слова имени - он уже ноль.
        TABLE_BUF[i * 32 + 24] = (size & 0xFFFF) as u16;
        TABLE_BUF[i * 32 + 25] = (size >> 16) as u16;
        TABLE_BUF[i * 32 + 26] = (start & 0xFFFF) as u16;
        TABLE_BUF[i * 32 + 27] = (start >> 16) as u16;
        TABLE_BUF[i * 32 + 28] = FLAG_FILE as u16;
    }
}

/// Запись i очищается (слот свободен).
unsafe fn table_clear_entry(i: usize) {
    unsafe {
        for w in 0..32usize {
            TABLE_BUF[i * 32 + w] = 0;
        }
    }
}

/// Первый свободный слот таблицы (flags == 0).
fn table_first_free() -> Option<usize> {
    for i in 0..TABLE_ENTRIES {
        if entry_flags(i) == 0 {
            return Some(i);
        }
    }
    None
}

/// Блоки [start, start+need) свободны, кроме уже принадлежащих
/// файлу from (свои биты при росте чужими не считаются).
fn run_free(start: u32, need: u32, from_start: u32, from_need: u32) -> bool {
    let total = super_total_blocks();
    if (start + need) > total {
        return false;
    }
    for b in 0..need {
        let blk = start + b;
        let in_file = blk >= from_start && blk < from_start + from_need;
        if !in_file && bitmap_bit(blk) != 0 {
            return false;
        }
    }
    true
}

/// Занять биты [start, start+need), кроме уже принадлежащих файлу.
unsafe fn run_allocate(start: u32, need: u32, from_start: u32, from_need: u32) {
    unsafe {
        for b in 0..need {
            let blk = start + b;
            let in_file = blk >= from_start && blk < from_start + from_need;
            if !in_file {
                bitmap_set_bit(blk);
            }
        }
    }
}

/// Освободить биты [start, start+need).
unsafe fn run_release(start: u32, need: u32) {
    unsafe {
        for b in 0..need {
            bitmap_clear_bit(start + b);
        }
    }
}

/// Пишет len байт в блоки [start, start+need): по секторам из
/// обнуляемого буфера - хвост сектора всегда НУЛИ (контракт 16d:
/// ужатый файл читается сырым сектором как "данные + нули").
unsafe fn data_write(start: u32, need: u32, data: *const u8, len: usize) -> bool {
    unsafe {
        static mut SEC: [u16; 256] = [0; 256];
        let sec = core::ptr::addr_of_mut!(SEC) as *mut u8;
        for s in 0..need as usize {
            core::ptr::write_bytes(sec, 0, 512);
            let off = s * 512;
            let chunk = if off < len { len - off } else { 0 };
            let n = if chunk > 512 { 512 } else { chunk };
            if n > 0 {
                core::ptr::copy_nonoverlapping(data.add(off), sec, n);
            }
            if !ata::ata_write_sectors(DATA_START + start + s as u32, 1, sec as *const u8) {
                return false;
            }
        }
        true
    }
}

/// Создаёт/перезаписывает файл name данными data[..len], возвращает
/// стартовый блок. Файлы ОФС - ПОДРЯД идущие блоки, поэтому рост
/// при занятом месте за файлом переезжает целиком в новый подряд
/// (старые биты освобождаются). Хвост сектора - нули; карта и
/// таблица после изменения сбрасываются на диск.
pub unsafe fn ofs_save_file(name: &[u8], data: *const u8, len: usize) -> Option<u32> {
    unsafe {
        if name.is_empty() || name.len() > 47 || len > 0x7FFF_FFFF {
            return None;
        }
        let size = len as u32;
        let need = if size == 0 { 0 } else { (size + 511) / 512 };

        let slot = match ofs_find(name) {
            Some(i) => i,
            None => match table_first_free() {
                Some(i) => i,
                None => return None, // таблица полна
            },
        };

        let exists = entry_flags(slot) == FLAG_FILE;
        let old_start = if exists { entry_start(slot) } else { 0 };
        let old_size = if exists { entry_size(slot) } else { 0 };
        let old_need = if old_size == 0 { 0 } else { (old_size + 511) / 512 };

        let start;
        if need == 0 {
            // пустой файл: блоки не нужны (старые освобождаются)
            if old_need > 0 {
                run_release(old_start, old_need);
            }
            start = 0;
        } else if old_need == 0 {
            // новый файл (или был пуст): первый подряд из need блоков
            let total = super_total_blocks();
            let mut found = None;
            let mut b = 0u32;
            while b + need <= total {
                if run_free(b, need, 0, 0) {
                    found = Some(b);
                    break;
                }
                b += 1;
            }
            match found {
                Some(s) => {
                    run_allocate(s, need, 0, 0);
                    start = s;
                }
                None => return None, // диск полон
            }
        } else if run_free(old_start, need, old_start, old_need) {
            // растёт на месте (или ужинается): лишний хвост - наружу
            if need > old_need {
                run_allocate(old_start, need, old_start, old_need);
            } else if need < old_need {
                run_release(old_start + need, old_need - need);
            }
            start = old_start;
        } else {
            // на месте не помещается - переезд в новый подряд
            let total = super_total_blocks();
            let mut found = None;
            let mut b = 0u32;
            while b + need <= total {
                if run_free(b, need, old_start, old_need) {
                    found = Some(b);
                    break;
                }
                b += 1;
            }
            match found {
                Some(s) => {
                    // данные в новый подряд, потом перераспределение битов
                    if !data_write(s, need, data, len) {
                        return None;
                    }
                    run_allocate(s, need, 0, 0);
                    run_release(old_start, old_need);
                    table_set_entry(slot, name, size, s);
                    if !meta_writeback() {
                        return None;
                    }
                    return Some(s);
                }
                None => return None, // диск полон
            }
        }

        // общий путь: данные на месте (новый/рост/сжатие)
        if need > 0 && !data_write(start, need, data, len) {
            return None;
        }
        table_set_entry(slot, name, size, start);
        if !meta_writeback() {
            return None;
        }
        Some(start)
    }
}

/// Удаляет файл name: биты блоков сбрасываются, запись таблицы
/// очищается, карта и таблица пишутся обратно. true = удалён.
pub unsafe fn ofs_delete(name: &[u8]) -> bool {
    unsafe {
        let i = match ofs_find(name) {
            Some(i) => i,
            None => return false,
        };
        let size = entry_size(i);
        let start = entry_start(i);
        if size > 0 {
            let need = (size + 511) / 512;
            run_release(start, need);
        }
        table_clear_entry(i);
        meta_writeback()
    }
}

// ---------- CP866 <-> UTF-8 ----------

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

/// Обратное: байт CP866 -> Unicode. None = нет обратного мапа
/// (псевдографика и прочее в имена ОФС не попадает).
pub fn cp866_to_uni(b: u8) -> Option<u16> {
    match b {
        0x80..=0xAF => Some(0x0410 + (b as u16 - 0x80)), // А..п
        0xE0..=0xEF => Some(0x0440 + (b as u16 - 0xE0)), // р..я
        0xF0 => Some(0x0401),                            // Ё
        0xF1 => Some(0x0451),                            // ё
        0x00..=0x7F => Some(b as u16),                   // ASCII как есть
        _ => None,
    }
}

/// Байт CP866 -> символы UTF-8 (1-2 байта) в out; возвращает число
/// записанных байтов (0 = нет обратного мапа).
pub fn cp866_to_utf8_byte(b: u8, out: &mut [u8; 2]) -> usize {
    match cp866_to_uni(b) {
        Some(cp) if cp < 0x80 => {
            out[0] = cp as u8;
            1
        }
        Some(cp) => {
            out[0] = 0xC0 | (cp >> 6) as u8;
            out[1] = 0x80 | (cp & 0x3F) as u8;
            2
        }
        None => 0,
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

/// Валиден ли UTF-8 (RFC 3629: длины 1-4, overlong и суррогаты -
/// невалидны). 17d.2, для type: валидный UTF-8 перекодируется на
/// экран, иначе файл - CP866/CP1251 и решает их распознаватель.
pub fn utf8_check(src: &[u8]) -> bool {
    let mut i = 0usize;
    while i < src.len() {
        let b = src[i];
        let n = if b < 0x80 {
            1
        } else if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            return false; // 0xF8+ и байты-продолжения без начала
        };
        if i + n > src.len() {
            return false;
        }
        for k in 1..n {
            if src[i + k] & 0xC0 != 0x80 {
                return false;
            }
        }
        let cp = match n {
            1 => b as u32,
            2 => (((b & 0x1F) as u32) << 6) | ((src[i + 1] & 0x3F) as u32),
            3 => {
                (((b & 0x0F) as u32) << 12)
                    | (((src[i + 1] & 0x3F) as u32) << 6)
                    | ((src[i + 2] & 0x3F) as u32)
            }
            _ => {
                (((b & 0x07) as u32) << 18)
                    | (((src[i + 1] & 0x3F) as u32) << 12)
                    | (((src[i + 2] & 0x3F) as u32) << 6)
                    | ((src[i + 3] & 0x3F) as u32)
            }
        };
        if (n == 2 && cp < 0x80)
            || (n == 3 && cp < 0x800)
            || (n == 4 && cp < 0x10000)
            || cp > 0x10FFFF
            || (0xD800..=0xDFFF).contains(&cp)
        {
            return false;
        }
        i += n;
    }
    true
}

/// Байт CP1251 -> CP866 (17d.2, для type). Формула вместо таблицы:
/// А..П (C0-CF) -> 80-8F, Р..Я (D0-DF) -> 90-9F, а..п (E0-EF) ->
/// A0-AF - все три сдвигом -0x40; р..я (F0-FF) -> E0-EF сдвигом
/// -0x10; Ё (A8) -> F0, ё (B8) -> F1. Остальное (ASCII, знаки) -
/// как есть. Проверено roundtrip'ом в host-тесте 17d.2.
pub fn cp1251_to_cp866_byte(b: u8) -> u8 {
    match b {
        0xC0..=0xEF => b - 0x40,
        0xF0..=0xFF => b - 0x10,
        0xA8 => 0xF0, // Ё
        0xB8 => 0xF1, // ё
        _ => b,
    }
}

/// Похоже ли содержимое на CP1251 (17d.2, эвристика для type):
/// кириллица CP1251 живёт в 0xC0-0xFF, а у CP866-кириллицы эти
/// диапазоны заняты только рамками псевдографики (в тексте их нет).
/// Двусмысленность остаётся для CP1251-текста целиком из а..п
/// (E0-EF совпадает с CP866 р..я) - такие файлы лучше сразу
/// хранить в CP866.
pub fn looks_cp1251(src: &[u8]) -> bool {
    src.iter()
        .any(|&b| (0xC0..=0xDF).contains(&b) || (0xF0..=0xFF).contains(&b))
}

// ---------- оболочка: аргументы команд (17b) ----------

/// Байты CP866 -> UTF-8 имя файла ОФС (таблица хранит UTF-8).
/// None: пустое имя или длиннее 47 байт (предел mkofs).
pub fn arg_to_name(arg: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    for &b in arg {
        let mut out = [0u8; 2];
        let n = cp866_to_utf8_byte(b, &mut out);
        if n == 0 {
            v.push(b'?'); // нет мапа - видимый заменитель
        } else {
            v.extend_from_slice(&out[..n]);
        }
        if v.len() > 47 {
            return None;
        }
    }
    if v.is_empty() {
        return None;
    }
    Some(v)
}

/// Разбор строки команды: до первого пробела - команда, дальше -
/// аргумент (ведущие пробелы аргумента пропускаются).
pub fn split_cmd(line: &[u8]) -> (&[u8], &[u8]) {
    match line.iter().position(|&b| b == b' ') {
        Some(pos) => {
            let mut rest = &line[pos + 1..];
            while let Some(&b' ') = rest.first() {
                rest = &rest[1..];
            }
            (&line[..pos], rest)
        }
        None => (line, &[]),
    }
}

/// Разбор АРГУМЕНТА команды с кавычками (17d) - то, что после имени
/// команды (split_cmd). Возвращает (имя_арг, остаток) или Err с
/// понятным текстом ошибки.
///   `"имя с пробелом" хвост` -> ("имя с пробелом", "хвост")
///   `имя хвост`              -> ("имя", "хвост")
/// Хвост: за закрывающей кавычкой снимается ОДИН пробел-разделитель,
/// без кавычек имя кончается на первом пробеле (лишние пробелы
/// снимаются). Хвостовые пробелы имени тоже снимаются - раньше
/// `type файл.txt ` (с невидимым хвостом) ломало поиск файла.
pub fn split_arg(rest: &[u8]) -> Result<(&[u8], &[u8]), &'static str> {
    if rest.first() == Some(&b'"') {
        let body = &rest[1..];
        let end = match body.iter().position(|&b| b == b'"') {
            Some(e) => e,
            None => return Err("нет закрывающей кавычки"),
        };
        let name = &body[..end];
        if name.is_empty() {
            return Err("имя в кавычках пустое");
        }
        let mut tail = &body[end + 1..];
        while let Some(&b' ') = tail.first() {
            tail = &tail[1..];
        }
        return Ok((name, tail));
    }
    let (name, tail) = match rest.iter().position(|&b| b == b' ') {
        Some(pos) => (&rest[..pos], &rest[pos + 1..]),
        None => (rest, &[][..]),
    };
    let name = {
        let mut n = name;
        while let Some(&b' ') = n.last() {
            n = &n[..n.len() - 1];
        }
        n
    };
    let mut tail = tail;
    while let Some(&b' ') = tail.first() {
        tail = &tail[1..];
    }
    if name.is_empty() {
        return Err("имя пустое");
    }
    Ok((name, tail))
}
