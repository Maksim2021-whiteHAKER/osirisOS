// osiris-kernel/src/main.rs - этап 16d: запись в ОФС (ata_write +
// ofs_save_file/ofs_delete) + сохранение из редактора по Esc-S.
// Ожидаемый вывод в QEMU:
//   15c: kucha 7/7 OK
//   16a: ata 3/3 OK
//   16b: ofs 4/4 OK (ls 5 файлов + привет.txt на экране)
//   16c: 3/3 OK (kbd декодер, буфер, отрисовка)
//   16d: 3/3 OK (запись ATA, создание+рост файла, ужать+удалить;
//        в конце t3 тесты 16b повторяются: диск вернулся к исходному)
//   затем редактор привет.txt: Esc-S ПИШЕТ в ОФС ("Сохранено в ОФС:
//   N байт, блок B"), Q/й - выход; прощальный экран перечитывает
//   привет.txt с диска - доказательство, что байты дошли до носителя.
//
// Тесты 16d пишут в одноразовый файл тест16д.tmp (создать/вырастить/
// ужать/удалить), поэтому прогон идемпотентен: на диске после него
// ровно 5 файлов, 14 блоков - регрессия 16b зелёная и на втором
// запуске QEMU. привет.txt меняет только реальное Esc-S.
#![no_std]
#![no_main]
// alloc_error_handler на свежем Rust (>= 1.68) не нужен - есть
// дефолтный OOM-handler. Если компилятор попросит - верни
// #![feature(alloc_error_handler)] и добавь handler из истории.

extern crate alloc;
mod allocator;
mod ata;
mod editor;
mod kbd;
mod ofs;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::panic::PanicInfo;

/// Заголовок ядра: stage2 читает 16 байт @ LBA 16 и делает jmp [0x20008].
/// size @4 пропатчит deploy.ps1.
#[repr(C)]
pub struct KernelHeader {
    pub magic: u32,
    pub size: u32,
    pub entry_point: unsafe extern "C" fn() -> !,
}

#[used]
#[allow(dead_code)]
#[link_section = ".header"]
static HEADER: KernelHeader = KernelHeader {
    magic: 0x5349524F, // "OSIR" LE
    size: 0,
    entry_point: _start,
};

// ---------- VGA: курсорный вывод с прокруткой ----------

const VGA: usize = 0xb8000;
const COLS: usize = 80;
const ROWS: usize = 25;
const ATTR_DEF: u8 = 0x07;
const ATTR_OK: u8 = 0x0A;
const ATTR_ERR: u8 = 0x4C;

static mut CUR: usize = 0;

fn put_cell(i: usize, ch: u8, attr: u8) {
    let p = (VGA + i * 2) as *mut u8;
    unsafe {
        *p = ch;
        *p.add(1) = attr;
    }
}

fn kclear() {
    for i in 0..COLS * ROWS {
        put_cell(i, b' ', ATTR_DEF);
    }
    unsafe { CUR = 0 };
}

fn kscroll() {
    unsafe {
        core::ptr::copy(
            (VGA + COLS * 2) as *const u8,
            VGA as *mut u8,
            (ROWS - 1) * COLS * 2,
        );
    }
    for c in 0..COLS {
        put_cell((ROWS - 1) * COLS + c, b' ', ATTR_DEF);
    }
}

fn kputc(c: u8, attr: u8) {
    unsafe {
        if c == b'\n' {
            CUR = (CUR / COLS + 1) * COLS;
        } else {
            if CUR >= COLS * ROWS {
                kscroll();
                CUR = (ROWS - 1) * COLS;
            }
            put_cell(CUR, c, attr);
            CUR += 1;
        }
        if CUR >= COLS * ROWS {
            kscroll();
            CUR = (ROWS - 1) * COLS;
        }
    }
}

fn kputs_c(s: &str, attr: u8) {
    for b in s.bytes() {
        kputc(b, attr);
    }
}

fn kputs(s: &str) {
    kputs_c(s, ATTR_DEF);
}

/// Десятичное число (размеры ядра/файлов).
fn kputdec(mut n: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    while i < buf.len() {
        kputc(buf[i], ATTR_DEF);
        i += 1;
    }
}

/// Байты (уже CP866) на экран - имена и тексты ОФС.
fn kputs_cp866(bytes: &[u8]) {
    for &b in bytes {
        kputc(b, ATTR_DEF);
    }
}

/// UTF-8 строку исходника -> CP866 на экран (русский интерфейс).
fn kputs_utf8(s: &str) {
    let mut out = [0u8; 160];
    let n = ofs::utf8_to_cp866(s.as_bytes(), &mut out);
    kputs_cp866(&out[..n]);
}

/// Прямая установка позиции вывода (для строк редактора).
fn kgoto(row: usize, col: usize) {
    unsafe { CUR = row * COLS + col };
}

// ---------- тесты кучи (15c, без изменений) ----------

// t0: Box/Vec/String через #[global_allocator] (мост над kmalloc/kfree).
// Главный признак 15c: после drop память реально возвращается в кучу.
fn t0_alloc_crates() -> bool {
    let b = Box::new(0x5349524Fu32);
    let mut v: Vec<u32> = Vec::with_capacity(8);
    for i in 0..100u32 {
        v.push(i * 7); // несколько переаллокаций: alloc -> copy -> free
    }
    let s = String::from("osiris-15c");
    let ok = *b == 0x5349524F
        && v.len() == 100
        && v[99] == 693
        && s.as_bytes() == b"osiris-15c";
    drop(s);
    drop(v);
    drop(b);
    ok && allocator::heap_allocations() == 0
}

// t1..t6 - сырые kmalloc/kfree
fn tests_15c() -> bool {
    unsafe {
        let mut ok = 0usize;

        // t1: базовое выделение, запись краёв и середины
        let a = allocator::kmalloc(64);
        let mut good = !a.is_null();
        if good {
            *a = 0xAA;
            *a.add(32) = 0x55;
            *a.add(63) = 0xAA;
            good = *a == 0xAA
                && *a.add(32) == 0x55
                && *a.add(63) == 0xAA
                && allocator::heap_allocations() == 1;
        }
        if good {
            ok += 1;
            kputs_c("[15c] t1 alloc+write OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t1 FAIL\n", ATTR_ERR);
        }

        // t2: два блока не перекрываются
        let b = allocator::kmalloc(128);
        good = !b.is_null() && !a.is_null() && b != a;
        if good {
            *b = 0xBB;
            *b.add(127) = 0xBB;
            good = *a == 0xAA
                && *a.add(63) == 0xAA
                && *b == 0xBB
                && *b.add(127) == 0xBB;
        }
        if good {
            ok += 1;
            kputs_c("[15c] t2 two blocks OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t2 FAIL\n", ATTR_ERR);
        }

        // t3: free -> повторное выделение на тот же адрес
        let fa = !a.is_null() && allocator::kfree(a);
        let fb = !b.is_null() && allocator::kfree(b);
        let mut good = fa && fb && allocator::heap_allocations() == 0;
        let a3 = allocator::kmalloc(64);
        good = good && !a3.is_null() && a3 == a; // first fit вернул тот же блок
        good = good && allocator::kfree(a3) && allocator::heap_allocations() == 0;
        if good {
            ok += 1;
            kputs_c("[15c] t3 free+reuse OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t3 FAIL\n", ATTR_ERR);
        }

        // t4: слияние вперёд - три соседних блока -> один большой
        let d = allocator::kmalloc(200);
        let e = allocator::kmalloc(200);
        let f = allocator::kmalloc(200);
        good = !d.is_null() && !e.is_null() && !f.is_null();
        if good {
            allocator::kfree(d);
            allocator::kfree(e);
            allocator::kfree(f);
            let want = allocator::heap_free() - 32;
            let big = allocator::kmalloc(want);
            good = !big.is_null();
            if good {
                *big = 0x11;
                *big.add(want - 1) = 0x11;
                good = *big == 0x11 && *big.add(want - 1) == 0x11;
                allocator::kfree(big);
            }
        }
        if good {
            ok += 1;
            kputs_c("[15c] t4 merge fwd OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t4 FAIL\n", ATTR_ERR);
        }

        // t5: слияние назад (с остатком от деления блока)
        let x = allocator::kmalloc(200);
        let y = allocator::kmalloc(200);
        let z = allocator::kmalloc(200);
        good = !x.is_null() && !y.is_null() && !z.is_null();
        if good {
            allocator::kfree(x);             // x свободен целиком
            let x2 = allocator::kmalloc(64); // делит его: остаток 112 перед y
            good = x2 == x;
            allocator::kfree(y);             // y сливается назад с остатком:
                                             // 112 + 24 + 200 = 336
            // На большой куче 312 влезает и в хвостовой свободный блок,
            // поэтому проверяем и адрес: слитый кусок начинается на
            // x2 + заголовок + 64.
            let w = allocator::kmalloc(312);
            good = good
                && !w.is_null()
                && w == x2.add(allocator::HEADER_SIZE + 64);
            if !w.is_null() {
                allocator::kfree(w);
            }
            allocator::kfree(x2);
            allocator::kfree(z);
            good = good && allocator::heap_allocations() == 0;
        }
        if good {
            ok += 1;
            kputs_c("[15c] t5 merge back OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t5 FAIL\n", ATTR_ERR);
        }

        // t6: защита от ошибок
        let g = allocator::kmalloc(100);
        let g_ok = !g.is_null()
            && allocator::kfree(g)
            && !allocator::kfree(g); // двойной free -> false
        let g2 = allocator::kmalloc(100);
        let magic_ok = !g2.is_null() && allocator::kfree(g2);
        let oom = allocator::kmalloc(allocator::heap_size() + 1).is_null();
        let zero = allocator::kmalloc(0).is_null();
        let nul = allocator::kfree(core::ptr::null_mut()) == false;
        let good = g_ok && magic_ok && oom && zero && nul;
        if good {
            ok += 1;
            kputs_c("[15c] t6 guards OK\n", ATTR_OK);
        } else {
            kputs_c("[15c] t6 FAIL\n", ATTR_ERR);
        }

        ok == 6
    }
}

// ---------- тесты ATA (16a, без изменений) ----------

// буфер одного сектора (512 байт)
static mut SECTOR: [u16; 256] = [0; 256];

fn tests_16a() -> bool {
    let mut ok = 0usize;

    // t1: IDENTIFY - диск отвечает; число LBA-секторов лежит в словах
    // 60/61 (в 57/58 - ёмкость в CHS-геометрии, у QEMU они не равны
    // числу секторов образа). Образ от makehdd всегда 10 МБ = 20480.
    let ident_ok = ata::ata_identify();
    let total = (ata::ident_word(60) as u32) | ((ata::ident_word(61) as u32) << 16);
    let mut good = ident_ok && total == 20480;
    if good {
        ok += 1;
        kputs_c("[16a] t1 identify OK ", ATTR_OK);
        kputdec(total as usize);
        kputs(" sektorov\n");
    } else {
        kputs_c("[16a] t1 identify FAIL\n", ATTR_ERR);
        // диагностика: если нули - сам IDENTIFY не прошёл;
        // если числа есть - смотрим, в каких словах они лежат
        kputs("  ident: 57=");
        kputdec(ata::ident_word(57) as usize);
        kputs(" 58=");
        kputdec(ata::ident_word(58) as usize);
        kputs(" 60=");
        kputdec(ata::ident_word(60) as usize);
        kputs(" 61=");
        kputdec(ata::ident_word(61) as usize);
        kputs("\n");
    }

    // t2: LBA 0 - загрузочный сектор stage1: сигнатура 55AA (байты 510-511)
    good = unsafe { ata::ata_read_sectors(0, 1, core::ptr::addr_of_mut!(SECTOR) as *mut u8) };
    good = good && unsafe { SECTOR[255] == 0xAA55 };
    if good {
        ok += 1;
        kputs_c("[16a] t2 mbr 55AA OK\n", ATTR_OK);
    } else {
        kputs_c("[16a] t2 mbr 55AA FAIL\n", ATTR_ERR);
    }

    // t3: LBA 16 - OSIR-заголовок ядра: magic + разумный размер
    good = unsafe { ata::ata_read_sectors(16, 1, core::ptr::addr_of_mut!(SECTOR) as *mut u8) };
    let magic = unsafe { (SECTOR[0] as u32) | ((SECTOR[1] as u32) << 16) };
    let size = unsafe { (SECTOR[2] as u32) | ((SECTOR[3] as u32) << 16) };
    good = good && magic == 0x5349524F && size > 512 && size <= 131072;
    if good {
        ok += 1;
        kputs_c("[16a] t3 osir OK, kernel ", ATTR_OK);
        kputdec(size as usize);
        kputs(" bayt\n");
    } else {
        kputs_c("[16a] t3 osir FAIL\n", ATTR_ERR);
    }

    ok == 3
}

// ---------- тесты ОФС (16b, без изменений) ----------

// буфер сектора под содержимое файла
static mut FILE_BUF: [u16; 256] = [0; 256];

// привет.txt из mkofs.py (CP866, 51 байт) - эталон содержимого
static WANT_CONTENT: [u8; 51] = [
    0x8F, 0xE0, 0xA8, 0xA2, 0xA5, 0xE2, 0x20, 0xA8,
    0xA7, 0x20, 0x8E, 0x94, 0x91, 0x21, 0x0D, 0x0A,
    0x94, 0xA0, 0xA9, 0xAB, 0xAE, 0xA2, 0xA0, 0xEF,
    0x20, 0xE1, 0xA8, 0xE1, 0xE2, 0xA5, 0xAC, 0xA0,
    0x20, 0x8E, 0x91, 0x88, 0x90, 0x88, 0x91, 0x20,
    0xE0, 0xA0, 0xA1, 0xAE, 0xE2, 0xA0, 0xA5, 0xE2,
    0x2E, 0x0D, 0x0A,
];

/// Байт j из FILE_BUF (u16-сектор, little-endian).
unsafe fn file_byte(j: usize) -> u8 {
    unsafe {
        let w = FILE_BUF[j >> 1];
        if j & 1 == 0 { (w & 0xFF) as u8 } else { (w >> 8) as u8 }
    }
}

// Ожидания t2 - из лога mkofs последней сборки (5 файлов, блоки 0..13).
// Порядок записей в таблице = sorted(os.listdir) у mkofs.
fn tests_16b() -> bool {
    let mut ok = 0usize;

    // t1: суперблок
    let good = ofs::ofs_init() && ofs::super_table_entries() == 128;
    if good {
        ok += 1;
        kputs_c("[16b] t1 super OK: OFS1 v1, dannye s LBA ", ATTR_OK);
        kputdec(ofs::super_data_lba() as usize);
        kputs(", ");
        kputdec(ofs::super_total_blocks() as usize);
        kputs(" blokov\n");
    } else {
        kputs_c("[16b] t1 super FAIL\n", ATTR_ERR);
    }

    // t2: таблица - имена, размеры и стартовые блоки + ls на экран
    let exp: [(&str, u32, u32); 5] = [
        ("edit.bin", 3056, 0),
        ("hello2.bin", 884, 6),
        ("hello2c.bin", 916, 8),
        ("keytest.bin", 1256, 10),
        ("привет.txt", 51, 13),
    ];
    let mut count = 0usize;
    let mut tbl_ok = true;
    for i in 0..ofs::TABLE_ENTRIES {
        if ofs::entry_flags(i) == ofs::FLAG_FILE {
            if count < 5 {
                let e = &exp[count];
                let mut nm = [0u8; 48];
                let len = ofs::entry_name(i, &mut nm);
                tbl_ok = tbl_ok
                    && ofs::entry_size(i) == e.1
                    && ofs::entry_start(i) == e.2
                    && len == e.0.as_bytes().len()
                    && &nm[..len] == e.0.as_bytes();
            }
            count += 1;
        }
    }
    let good = tbl_ok && count == 5;
    if good {
        ok += 1;
        kputs_c("[16b] t2 tablica OK: ", ATTR_OK);
        kputdec(count);
        kputs(" fajlov, imena+razmery\n");
        // ls: показываем таблицу (имена UTF-8 -> CP866 шрифтом VGA)
        for i in 0..ofs::TABLE_ENTRIES {
            if ofs::entry_flags(i) == ofs::FLAG_FILE {
                let size = ofs::entry_size(i);
                let start = ofs::entry_start(i);
                let mut nm = [0u8; 48];
                let len = ofs::entry_name(i, &mut nm);
                let mut nm8 = [0u8; 48];
                let n8 = ofs::utf8_to_cp866(&nm[..len], &mut nm8);
                kputs("  ");
                kputs_cp866(&nm8[..n8]);
                let mut pad = n8;
                while pad < 12 {
                    kputc(b' ', ATTR_DEF);
                    pad += 1;
                }
                kputdec(size as usize);
                kputs(" bayt blok ");
                kputdec(start as usize);
                kputs("\n");
            }
        }
    } else {
        kputs_c("[16b] t2 tablica FAIL: ", ATTR_ERR);
        kputdec(count);
        kputs(" fajlov\n");
    }

    // t3: битовая карта - заняты ровно блоки 0..13
    let used = ofs::bitmap_used();
    let mut good = used == 14;
    for b in 0..14u32 {
        good = good && ofs::bitmap_bit(b) == 1;
    }
    if good {
        ok += 1;
        kputs_c("[16b] t3 bitmap OK: ", ATTR_OK);
        kputdec(used as usize);
        kputs(" blokov zanyato\n");
    } else {
        kputs_c("[16b] t3 bitmap FAIL\n", ATTR_ERR);
    }

    // t4: содержимое привет.txt - блок 13 -> LBA 294, 51 байт CP866
    let rd =
        unsafe { ofs::ofs_read_file(13, 51, core::ptr::addr_of_mut!(FILE_BUF) as *mut u8, 512) };
    let mut good = rd;
    for j in 0..51usize {
        good = good && unsafe { file_byte(j) == WANT_CONTENT[j] };
    }
    if good {
        ok += 1;
        kputs_c("[16b] t4 content OK: ", ATTR_OK);
        for j in 0..51usize {
            let b = unsafe { file_byte(j) };
            match b {
                b'\r' | b'\n' => kputc(b' ', ATTR_DEF),
                b => kputc(b, ATTR_DEF),
            }
        }
        kputs("\n");
    } else {
        kputs_c("[16b] t4 content FAIL\n", ATTR_ERR);
    }

    ok == 4
}

// ---------- тесты клавиатуры и редактора (16c, без изменений) ----------

fn tests_16c() -> bool {
    let mut ok = 0usize;

    // t1: декодер - таблицы этапа 14, CapsLock = РУС/ЛАТ
    let mut good = kbd::kbd_read_key() == 0; // пустой контроллер -> 0
    good = good && kbd::scancode_to_char(0x2C) == b'z' as i32;
    kbd::scancode_to_char(0x3A); // Caps -> русская
    good = good
        && kbd::is_rus()
        && kbd::scancode_to_char(0x2C) == 0xEF // я
        && kbd::scancode_to_char(0x10) == 0xA9; // й
    good = good && kbd::scancode_to_char(0x2A) == 0; // Shift вниз
    good = good && kbd::scancode_to_char(0x04) == 0xFC; // Shift+3 = №
    good = good && kbd::scancode_to_char(0xAA) == 0; // Shift вверх
    good = good && kbd::scancode_to_char(0x3A) == kbd::KEY_CAPS_LOCK; // Caps -> лат
    good = good && !kbd::is_rus() && kbd::scancode_to_char(0x2C) == b'z' as i32;
    // спецклавиши
    good = good
        && kbd::scancode_to_char(0x48) == kbd::KEY_UP
        && kbd::scancode_to_char(0x4B) == kbd::KEY_LEFT
        && kbd::scancode_to_char(0x4D) == kbd::KEY_RIGHT
        && kbd::scancode_to_char(0x50) == kbd::KEY_DOWN
        && kbd::scancode_to_char(0x52) == kbd::KEY_INSERT
        && kbd::scancode_to_char(0x53) == kbd::KEY_DELETE
        && kbd::scancode_to_char(0x47) == kbd::KEY_HOME
        && kbd::scancode_to_char(0x4F) == kbd::KEY_END;
    if good {
        ok += 1;
        kputs_c("[16c] t1 kbd OK: z/ya, Caps=rus/lat, strelki\n", ATTR_OK);
    } else {
        kputs_c("[16c] t1 kbd FAIL\n", ATTR_ERR);
    }

    // t2: файл в буфере редактора (привет.txt, блок 13)
    let rd =
        unsafe { ofs::ofs_read_file(13, 51, core::ptr::addr_of_mut!(FILE_BUF) as *mut u8, 512) };
    let mut bytes = [0u8; 51];
    for j in 0..51usize {
        bytes[j] = unsafe { file_byte(j) };
    }
    let mut d = editor::EdDoc::open(&bytes);
    // 51 байт, 3 строки: 2 текстовые + пустая после финального '\n'
    let good = rd && d.doc.len() == 51 && d.line_count() == 3;
    if good {
        ok += 1;
        kputs_c("[16c] t2 bufer OK: privet.txt 51 bayt\n", ATTR_OK);
    } else {
        kputs_c("[16c] t2 bufer FAIL\n", ATTR_ERR);
    }

    // t3: отрисовка - '\r' невидим, окно и курсор на месте
    let rows = d.visible_rows();
    let good = rows.len() == editor::TEXT_ROWS
        && rows[0][..] == WANT_CONTENT[0..14]   // "Привет из ОФС!"
        && rows[1][..] == WANT_CONTENT[16..49]  // "Файловая система ОСИРИС работает."
        && rows[2].is_empty()                   // хвостовая пустая строка
        && d.cursor_pos() == (1, 0);
    if good {
        ok += 1;
        kputs_c("[16c] t3 otrisovka OK: \\r nevidim, kursor (1,0)\n", ATTR_OK);
    } else {
        kputs_c("[16c] t3 otrisovka FAIL\n", ATTR_ERR);
    }

    ok == 3
}

// ---------- тесты записи в ОФС (16d) ----------

const NAME_PRIVET: &str = "привет.txt";
const NAME_SCRATCH: &str = "тест16д.tmp";

// буферы 16d: сектор под t1 и 1024 байта под перечитанный с диска файл
static mut T1W: [u16; 256] = [0; 256];
static mut T1R: [u16; 256] = [0; 256];
static mut SAVE_BUF: [u16; 512] = [0; 512];

/// Байт j из SAVE_BUF (u16, little-endian).
unsafe fn save_byte(j: usize) -> u8 {
    unsafe {
        let w = SAVE_BUF[j >> 1];
        if j & 1 == 0 { (w & 0xFF) as u8 } else { (w >> 8) as u8 }
    }
}

fn tests_16d() -> bool {
    let mut ok = 0usize;
    let dlba = ofs::super_data_lba();

    // t1: сырая запись ATA - шаблон в свободный блок данных 100
    // (LBA 381), чтение назад, сравнение, очистка сектора -
    // образ остаётся как был
    unsafe {
        for w in 0..256usize {
            T1W[w] = (w as u16) ^ 0x5A3C;
        }
        let w_ok = ata::ata_write_sectors(dlba + 100, 1, core::ptr::addr_of!(T1W) as *const u8);
        let r_ok = ata::ata_read_sectors(dlba + 100, 1, core::ptr::addr_of_mut!(T1R) as *mut u8);
        let mut same = w_ok && r_ok;
        for w in 0..256usize {
            same = same && T1R[w] == T1W[w];
        }
        for w in 0..256usize {
            T1W[w] = 0;
        }
        let z_ok = ata::ata_write_sectors(dlba + 100, 1, core::ptr::addr_of!(T1W) as *const u8);
        let good = same && z_ok;
        if good {
            ok += 1;
            kputs_c("[16d] t1 ata_write OK: LBA 381 zapis+chtenie\n", ATTR_OK);
        } else {
            kputs_c("[16d] t1 ata_write FAIL\n", ATTR_ERR);
        }
    }

    // t2: создать тест16д.tmp (100 байт), вырастить до 618 байт
    // (второй блок прямо за первым - рост на месте), перечитать
    // С ДИСКА в другой буфер и сравнить байт-в-байт
    let mut d1: Vec<u8> = Vec::new();
    d1.extend_from_slice(b"Zapisano yadrom OSIRIS - etap 16d.\r\n");
    while d1.len() < 100 {
        d1.push(b'a' + (d1.len() % 26) as u8);
    }
    let mut d2 = d1.clone();
    let mut tail = [0u8; 64];
    let tn = ofs::utf8_to_cp866("Строка 16д: диск принимает правки редактора.\r\n".as_bytes(), &mut tail);
    d2.extend_from_slice(&tail[..tn]);
    while d2.len() < 616 {
        d2.push(b'x');
    }
    d2.push(b'\r');
    d2.push(b'\n');
    // d2 = 618 байт > 512: нужны 2 блока

    let s1 = unsafe { ofs::ofs_save_file(NAME_SCRATCH.as_bytes(), d1.as_ptr(), d1.len()) };
    let mut good = s1 == Some(14) && ofs::bitmap_used() == 15;
    if let Some(i) = ofs::ofs_find(NAME_SCRATCH.as_bytes()) {
        let mut nm = [0u8; 48];
        let len = ofs::entry_name(i, &mut nm);
        good = good
            && ofs::entry_size(i) == d1.len() as u32
            && ofs::entry_start(i) == 14
            && len == NAME_SCRATCH.len()
            && &nm[..len] == NAME_SCRATCH.as_bytes();
    } else {
        good = false;
    }
    // рост до 618: второй блок сразу за файлом
    let s2 = unsafe { ofs::ofs_save_file(NAME_SCRATCH.as_bytes(), d2.as_ptr(), d2.len()) };
    good = good && s2 == Some(14) && ofs::bitmap_used() == 16 && ofs::bitmap_bit(15) == 1;
    if let Some(i) = ofs::ofs_find(NAME_SCRATCH.as_bytes()) {
        good = good && ofs::entry_size(i) == d2.len() as u32 && ofs::entry_start(i) == 14;
    } else {
        good = false;
    }
    let rd = unsafe {
        ofs::ofs_read_file(14, d2.len() as u32, core::ptr::addr_of_mut!(SAVE_BUF) as *mut u8, 1024)
    };
    good = good && rd;
    for j in 0..d2.len() {
        good = good && unsafe { save_byte(j) } == d2[j];
    }
    if good {
        ok += 1;
        kputs_c("[16d] t2 sohranenie+rost OK: ", ATTR_OK);
        kputdec(d2.len());
        kputs(" bayt, bloki 14-15, perechitano s diska\n");
    } else {
        kputs_c("[16d] t2 sohranenie+rost FAIL\n", ATTR_ERR);
    }

    // t3: ужать до 20 байт (хвост сектора - нули), удалить файл и
    // убедиться, что диск вернулся к исходному: повтор тестов 16b
    let s3 = unsafe { ofs::ofs_save_file(NAME_SCRATCH.as_bytes(), d1.as_ptr(), 20) };
    let mut good = s3 == Some(14) && ofs::bitmap_used() == 15 && ofs::bitmap_bit(15) == 0;
    // сырое чтение блока 14: 20 байтов данных, дальше - нули
    let rd =
        unsafe { ata::ata_read_sectors(dlba + 14, 1, core::ptr::addr_of_mut!(SAVE_BUF) as *mut u8) };
    good = good && rd;
    for j in 0..20usize {
        good = good && unsafe { save_byte(j) } == d1[j];
    }
    for j in 20..512usize {
        good = good && unsafe { save_byte(j) } == 0;
    }
    let del = unsafe { ofs::ofs_delete(NAME_SCRATCH.as_bytes()) };
    good = good
        && del
        && ofs::bitmap_used() == 14
        && ofs::bitmap_bit(14) == 0
        && ofs::ofs_find(NAME_SCRATCH.as_bytes()).is_none();
    // привет.txt не тронут, диск как был: полный повтор 16b (4 теста)
    good = good && tests_16b();
    if good {
        ok += 1;
        kputs_c("[16d] t3 udat+chistyy disk OK: 16b povtorno 4/4\n", ATTR_OK);
    } else {
        kputs_c("[16d] t3 udat+chistyy disk FAIL\n", ATTR_ERR);
    }

    ok == 3
}

// ---------- интерактивный редактор ----------

fn draw_editor(d: &mut editor::EdDoc, hint: &str) {
    kclear();
    // шапка (строка 0)
    kgoto(0, 0);
    kputs_utf8("Осирис-редактор: привет.txt   Esc-меню\n");

    // текст (строки 1..22)
    let rows = d.visible_rows();
    for (r, line) in rows.iter().enumerate() {
        let row = 1 + r;
        for c in 0..editor::SCR_W {
            let ch = if c < line.len() { line[c] } else { b' ' };
            put_cell(row * COLS + c, ch, ATTR_DEF);
        }
    }

    // статус (строка 23)
    let (row, col) = d.cursor_pos();
    kgoto(23, 0);
    if d.insert_mode {
        kputs_utf8("[ВСТАВКА]");
    } else {
        kputs_utf8("[ЗАМЕНА]");
    }
    kputs_utf8(if kbd::is_rus() { " [Рус]" } else { " [Лат]" });
    kputs_utf8(" [");
    kputdec(d.doc.len());
    kputs_utf8(" байт] ");
    kputs_utf8(hint);

    // подсказка (строка 24)
    kgoto(24, 0);
    kputs_utf8("Ins-режим  Caps Lock-рус/англ  Стрелки/Home/End/Bksp/Del  Esc-меню");

    // аппаратный курсор
    editor::hw_cursor(row * COLS + col);
}

/// Открывает привет.txt из ОФС (по имени, блок берётся из таблицы)
/// и крутит цикл ввода. Возвращает (есть несохранённые правки,
/// число сохранений за сеанс).
fn run_editor() -> (bool, usize) {
    kbd::set_rus(false); // редактор стартует по-английски (как этап 14)

    // чтение файла из ОФС по имени (16d: не хардкод блока)
    let mut d = editor::EdDoc::new();
    if let Some(i) = ofs::ofs_find(NAME_PRIVET.as_bytes()) {
        let size = ofs::entry_size(i) as usize;
        let start = ofs::entry_start(i);
        if size <= editor::ED_CAP {
            let mut buf: Vec<u8> = Vec::new();
            buf.resize(((size + 511) / 512) * 512, 0);
            if unsafe { ofs::ofs_read_file(start, size as u32, buf.as_mut_ptr(), buf.len()) } {
                d = editor::EdDoc::open(&buf[..size]);
            }
        }
    }

    let mut saves = 0usize;
    draw_editor(&mut d, "");
    loop {
        let k = kbd::kbd_read_key();
        if k == 0 {
            continue; // опрос без IDT: busy-loop, как os_read_key в edit.c
        }
        if k == kbd::KEY_ESC {
            draw_editor(&mut d, "Esc: S/ы - сохранить в ОФС, Q/й - выйти без сохранения");
            loop {
                let m = kbd::kbd_read_key();
                if m == 0 {
                    continue;
                }
                if m == b'q' as i32 || m == b'Q' as i32 || m == 0xA9 {
                    // выйти (несохранённые правки, если есть, теряются)
                    return (d.modified, saves);
                }
                if m == b's' as i32 || m == b'S' as i32 || m == 0xEB {
                    // СОХРАНИТЬ: документ (CP866) -> ОФС, метаданные на диск
                    match unsafe {
                        ofs::ofs_save_file(NAME_PRIVET.as_bytes(), d.doc.as_ptr(), d.doc.len())
                    } {
                        Some(start) => {
                            d.mark_saved();
                            saves += 1;
                            let msg = format!(
                                "Сохранено в ОФС: {} байт, блок {} (любая клавиша)",
                                d.doc.len(),
                                start
                            );
                            draw_editor(&mut d, &msg);
                        }
                        None => {
                            draw_editor(&mut d, "ОШИБКА сохранения в ОФС (любая клавиша)");
                        }
                    }
                    loop {
                        let w = kbd::kbd_read_key();
                        if w != 0 {
                            break;
                        }
                    }
                    break;
                }
                break; // другая клавиша - продолжить работу
            }
            draw_editor(&mut d, "");
            continue;
        }
        d.key(k);
        draw_editor(&mut d, "");
    }
}

// ---------- точка входа ----------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // куча - ДО любых Box/Vec/String
    allocator::init_heap();

    kclear();
    kputs("OSIRIS 16d: zapis v OFS + redaktor sohranyaet\n");

    // --- куча (15c) ---
    let ok0 = t0_alloc_crates();
    kputs_c(
        if ok0 { "[15c] t0 Box/Vec/String OK\n" } else { "[15c] t0 Box/Vec/String FAIL\n" },
        if ok0 { ATTR_OK } else { ATTR_ERR },
    );

    let okheap = ok0 && tests_15c();
    kputs_c(
        if okheap { "15c: kucha 7/7 OK\n" } else { "15c: FAIL - sm. stroki vyshe\n" },
        if okheap { ATTR_OK } else { ATTR_ERR },
    );

    // --- ATA (16a) ---
    let okata = tests_16a();
    kputs_c(
        if okata { "16a: ata 3/3 OK\n" } else { "16a: ata FAIL - sm. stroki vyshe\n" },
        if okata { ATTR_OK } else { ATTR_ERR },
    );

    // --- ОФС (16b) ---
    let okofs = tests_16b();
    kputs_c(
        if okofs { "16b: ofs 4/4 OK\n" } else { "16b: ofs FAIL - sm. stroki vyshe\n" },
        if okofs { ATTR_OK } else { ATTR_ERR },
    );

    // --- клавиатура + редактор (16c) ---
    let ok16c = tests_16c();
    kputs_c(
        if ok16c { "16c: 3/3 OK, redaktor zapuskaetsya\n" } else { "16c: FAIL - sm. stroki vyshe\n" },
        if ok16c { ATTR_OK } else { ATTR_ERR },
    );

    // --- запись в ОФС (16d) ---
    let ok16d = tests_16d();
    kputs_c(
        if ok16d { "16d: 3/3 OK, zapis rabotaet\n" } else { "16d: FAIL - sm. stroki vyshe\n" },
        if ok16d { ATTR_OK } else { ATTR_ERR },
    );

    // --- интерактивный редактор (привет.txt, Esc-S теперь пишет) ---
    let (changed, saves) = run_editor();

    kclear();
    kputs_utf8("Редактор закрыт - ядро живо (16d завершён)\n");
    if saves > 0 {
        kputs_utf8("Сохранений в ОФС за сеанс: ");
        kputdec(saves);
        kputs("\n");
    }
    if changed {
        kputs_utf8("Были несохранённые правки\n");
    }
    // доказательство записи: перечитываем привет.txt С ДИСКА
    kputs_utf8("На диске сейчас (привет.txt):\n");
    if let Some(i) = ofs::ofs_find(NAME_PRIVET.as_bytes()) {
        let size = ofs::entry_size(i) as usize;
        let start = ofs::entry_start(i);
        if size > 0 && size <= editor::ED_CAP {
            let mut buf: Vec<u8> = Vec::new();
            buf.resize(((size + 511) / 512) * 512, 0);
            if unsafe { ofs::ofs_read_file(start, size as u32, buf.as_mut_ptr(), buf.len()) } {
                let shown = if size < 200 { size } else { 200 };
                for &b in &buf[..shown] {
                    match b {
                        b'\r' => kputc(b' ', ATTR_DEF),
                        b => kputc(b, ATTR_DEF),
                    }
                }
                kputs("\n");
            }
        }
    }
    kputs("kucha: ");
    kputdec(allocator::heap_allocations());
    kputs(" alloc, svobodno ");
    kputdec(allocator::heap_free());
    kputs(" bayt\n");

    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) };
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    let vga = 0xb8000 as *mut u8;
    let error_msg = b"KERNEL PANIC!";
    for (i, &byte) in error_msg.iter().enumerate() {
        unsafe {
            *vga.offset(i as isize * 2) = byte;
            *vga.offset(i as isize * 2 + 1) = 0x4F;
        }
    }
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) }
    }
}
