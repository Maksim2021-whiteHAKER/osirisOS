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
//
// Запись (16d): ofs_save_file() - создать/вырастить/ужать/переехать,
// ofs_delete(); данные пишутся по секторам (хвост последнего - нули),
// таблица и битовая карта перезаписываются на диск ЦЕЛИКОМ, суперблок
// не трогается (все его поля при записи не меняются). ofs_find() -
// поиск записи по имени (UTF-8). Журнала в ОФС нет: отказ посреди
// save может оставить диск несогласованным - фиксировано комментарием.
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

// ---------- ввод (17b): CP866 -> UTF-8 ----------

/// Байт CP866 -> Unicode (обратна uni_to_cp866). None - не мапится
/// (псевдографика 0xB0..0xDF и прочие служебные).
pub fn cp866_to_uni(b: u8) -> Option<u16> {
    match b {
        0xF0 => Some(0x0401),                            // Ё
        0xF1 => Some(0x0451),                            // ё
        0x80..=0x9F => Some(0x0410 + (b - 0x80) as u16), // А..Я
        0xA0..=0xAF => Some(0x0430 + (b - 0xA0) as u16), // а..п
        0xE0..=0xEF => Some(0x0440 + (b - 0xE0) as u16), // р..я
        _ => None,
    }
}

/// CP866 -> UTF-8 (имя, набранное на клавиатуре: декодер 16c отдаёт
/// байты CP866, таблица ОФС хранит имена в UTF-8 - нужен обратный
/// проход к utf8_to_cp866). ASCII - как есть; unmapped - '?'.
/// Возвращает длину результата (записывает <= out.len() байт).
pub fn cp866_to_utf8(src: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0usize;
    for &b in src {
        let cp = if b < 0x80 {
            b as u16
        } else {
            match cp866_to_uni(b) {
                Some(cp) => cp,
                None => b'?' as u16,
            }
        };
        if cp < 0x80 {
            if n < out.len() {
                out[n] = cp as u8;
            }
            n += 1;
        } else {
            // кириллица U+0410..U+0451 - 2 байта UTF-8
            if n + 1 < out.len() {
                out[n] = 0xC0 | (cp >> 6) as u8;
                out[n + 1] = 0x80 | (cp & 0x3F) as u8;
            }
            n += 2;
        }
    }
    n
}

// ---------- разбор команд оболочки (17b, тестируется на host'е) ----------

/// Строка -> (команда, аргумент): команда до пробела, аргумент -
/// остаток (пробелы по краям пропущены). Пустая строка -> ("", "").
pub fn split_cmd(line: &[u8]) -> (&[u8], &[u8]) {
    let mut i = 0;
    while i < line.len() && line[i] == b' ' {
        i += 1;
    }
    let line = &line[i..];
    // хвостовые пробелы строки срезать: иначе аргумент несёт их
    // в ofs_find и файл "x" не находится по имени "x  "
    let mut end = line.len();
    while end > 0 && line[end - 1] == b' ' {
        end -= 1;
    }
    let line = &line[..end];
    let mut j = 0;
    while j < line.len() && line[j] != b' ' {
        j += 1;
    }
    let cmd = &line[..j];
    let mut k = j;
    while k < line.len() && line[k] == b' ' {
        k += 1;
    }
    (cmd, &line[k..])
}

/// Аргумент (CP866 с клавиатуры) -> имя ОФС (UTF-8) в куче. None -
/// пустое или слишком длинное: таблица хранит до 47 байт UTF-8
/// (48-й байт слота - всегда 0, имя без NUL в 48 не найдётся).
pub fn arg_to_name(arg: &[u8]) -> Option<alloc::vec::Vec<u8>> {
    if arg.is_empty() {
        return None;
    }
    let mut u = [0u8; 96];
    let n = cp866_to_utf8(arg, &mut u);
    if n == 0 || n > 47 {
        return None;
    }
    Some(u[..n].to_vec())
}

// ---------- запись (16d) ----------

static mut STAGE: [u16; 256] = [0; 256]; // сектор-буфер под запись

/// Установка/сброс бита блока в битовой карте (в памяти; на диск
/// пишут ofs_save_file/ofs_delete). Обратна bitmap_bit: тот же
/// порядок бит - от старшего бита байта.
fn bitmap_set_bit(block: u32, on: bool) {
    unsafe {
        let b = block as usize;
        let wi = b >> 4;
        let shift: u16 = if (b >> 3) & 1 == 1 { 8 } else { 0 };
        let mask: u16 = (0x80u16 >> ((b & 7) as u16)) << shift;
        BITMAP_BUF[wi] = if on {
            BITMAP_BUF[wi] | mask
        } else {
            BITMAP_BUF[wi] & !mask
        };
    }
}

fn set_entry_size(i: usize, size: u32) {
    unsafe {
        TABLE_BUF[i * 32 + 24] = (size & 0xFFFF) as u16;
        TABLE_BUF[i * 32 + 25] = (size >> 16) as u16;
    }
}

fn set_entry_start(i: usize, start: u32) {
    unsafe {
        TABLE_BUF[i * 32 + 26] = (start & 0xFFFF) as u16;
        TABLE_BUF[i * 32 + 27] = (start >> 16) as u16;
    }
}

fn set_entry_flags(i: usize, f: u8) {
    unsafe {
        TABLE_BUF[i * 32 + 28] = f as u16;
    }
}

/// Имя в слот (name <= 47 байт UTF-8) + нули до 48 байт.
fn set_entry_name(i: usize, name: &[u8]) {
    unsafe {
        for w in 0..24usize {
            TABLE_BUF[i * 32 + w] = 0;
        }
        for (k, &b) in name.iter().enumerate() {
            if k >= 47 {
                break;
            }
            let wi = i * 32 + (k >> 1);
            if k & 1 == 0 {
                TABLE_BUF[wi] |= b as u16;
            } else {
                TABLE_BUF[wi] |= (b as u16) << 8;
            }
        }
    }
}

/// Индекс записи файла по имени (UTF-8, до 47 байт) или None.
pub fn ofs_find(name: &[u8]) -> Option<usize> {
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

/// Первый подряд свободный отрезок из need блоков: Some(старт) или
/// None (места нет). need == 0 -> Some(0) без просмотра карты.
fn find_free_run(need: u32) -> Option<u32> {
    if need == 0 {
        return Some(0);
    }
    let total = super_total_blocks();
    let mut run = 0u32;
    let mut b = 0u32;
    while b < total {
        if bitmap_bit(b) == 0 {
            run += 1;
            if run == need {
                return Some(b + 1 - need);
            }
        } else {
            run = 0;
        }
        b += 1;
    }
    None
}

/// Сохраняет len байтов из data под именем name (UTF-8, до 47 байт).
/// Возвращает стартовый блок файла или None (нет места/слота, ошибка
/// записи). Логика распределения:
///   - need = ceil(len/512); если файл рос - сначала пробуем
///     ДОРАСТИТЬ НА МЕСТЕ (блоки прямо за файлом свободны), иначе
///     ПЕРЕЕХАТЬ на первый свободный отрезок; старые блоки
///     освобождаются только ПОСЛЕ успешного поиска нового отрезка;
///   - данные пишутся по сектору, хвост последнего сектора - нули;
///   - новое имя занимает первый свободный слот таблицы;
///   - на диск перезаписываются таблица (16 секторов) и битовая
///     карта (8); суперблок константный - не пишется.
pub unsafe fn ofs_save_file(name: &[u8], data: *const u8, len: usize) -> Option<u32> {
    unsafe {
        if name.is_empty() || name.len() > 47 {
            return None;
        }
        let need = ((len as u32) + BLOCK_SIZE - 1) / BLOCK_SIZE;
        let old = ofs_find(name).map(|i| (i, entry_start(i), entry_size(i)));
        let (mut start, have) = match old {
            Some((_, s, sz)) => (s, (sz + BLOCK_SIZE - 1) / BLOCK_SIZE),
            None => (0, 0),
        };

        if need > have {
            // вырастить: сначала на месте, иначе - переехать
            let mut fits_here = true;
            for b in have..need {
                if bitmap_bit(start + b) != 0 {
                    fits_here = false;
                    break;
                }
            }
            if fits_here {
                for b in have..need {
                    bitmap_set_bit(start + b, true);
                }
            } else {
                let ns = find_free_run(need)?;
                for b in 0..have {
                    bitmap_set_bit(start + b, false);
                }
                for b in 0..need {
                    bitmap_set_bit(ns + b, true);
                }
                start = ns;
            }
        } else if need < have {
            // ужать: освободить хвостовые блоки
            for b in need..have {
                bitmap_set_bit(start + b, false);
            }
        }

        // данные - по сектору, хвост нулями (len == 0: ничего не пишем)
        let stage = core::ptr::addr_of_mut!(STAGE) as *mut u8;
        for k in 0..need as usize {
            core::ptr::write_bytes(stage, 0, 512);
            let off = k * 512;
            let chunk = if len - off < 512 { len - off } else { 512 };
            if chunk > 0 {
                core::ptr::copy_nonoverlapping(data.add(off), stage, chunk);
            }
            if !ata::ata_write_sectors(DATA_START + start + k as u32, 1, stage as *const u8) {
                return None;
            }
        }

        // таблица: обновить существующую запись или создать новую
        let idx = match old {
            Some((i, _, _)) => i,
            None => match (0..TABLE_ENTRIES).find(|&i| entry_flags(i) == 0) {
                Some(i) => {
                    set_entry_name(i, name);
                    set_entry_flags(i, FLAG_FILE);
                    i
                }
                None => return None, // таблица полна (128 записей)
            },
        };
        set_entry_size(idx, len as u32);
        set_entry_start(idx, start);

        // метаданные на диск: таблица, затем битовая карта
        if !ata::ata_write_sectors(
            TABLE_LBA,
            TABLE_SECT as u8,
            core::ptr::addr_of!(TABLE_BUF) as *const u8,
        ) {
            return None;
        }
        if !ata::ata_write_sectors(
            BITMAP_LBA,
            BITMAP_SECT as u8,
            core::ptr::addr_of!(BITMAP_BUF) as *const u8,
        ) {
            return None;
        }
        Some(start)
    }
}

/// Удаляет файл по имени: слот таблицы обнуляется, блоки
/// освобождаются, таблица и битовая карта пишутся на диск.
/// false = файла нет (или ошибка записи).
pub unsafe fn ofs_delete(name: &[u8]) -> bool {
    unsafe {
        let i = match ofs_find(name) {
            Some(i) => i,
            None => return false,
        };
        let start = entry_start(i);
        let have = (entry_size(i) + BLOCK_SIZE - 1) / BLOCK_SIZE;
        for b in 0..have {
            bitmap_set_bit(start + b, false);
        }
        for w in 0..32usize {
            TABLE_BUF[i * 32 + w] = 0;
        }
        if !ata::ata_write_sectors(
            TABLE_LBA,
            TABLE_SECT as u8,
            core::ptr::addr_of!(TABLE_BUF) as *const u8,
        ) {
            return false;
        }
        if !ata::ata_write_sectors(
            BITMAP_LBA,
            BITMAP_SECT as u8,
            core::ptr::addr_of!(BITMAP_BUF) as *const u8,
        ) {
            return false;
        }
        true
    }
}
