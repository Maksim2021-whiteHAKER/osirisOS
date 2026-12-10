// osiris-kernel/src/main.rs - этап 17a: ring 3 + ABI v3.
// Ядро впервые опускается в КОЛЬЦО 3: свои GDT/TSS/IDT, syscall-гейт
// INT 0x30 (DPL3), запуск программ из ОФС через iretq-трамплин,
// обработка падений ("программа упала, ядро живо" - критерий
// дорожной карты, стадия 13). ABI v3 = слоты 0..12 этапа 14 + 13.
//
// Ожидаемый вывод в QEMU:
//   [17a] t1 GDT/IDT/TSS OK: str 0x28, sgdt/sidt nashe
//   15c: kucha 7/7 OK
//   16a: ata 3/3 OK
//   16b: ofs 4/4 OK (СТРУКТУРНЫЕ проверки: диск живой, 6 файлов)
//   16c: 3/3 OK (kbd декодер, буфер, отрисовка)
//   16d: 3/3 OK (запись ATA, создать/вырастить/ужать/удалить)
//   [17a] t2: ring3.bin в КОЛЬЦЕ 3 (вывод программы, Enter, exit 42)
//   [17a] t3: привет.txt как код -> ПРОГРАММА ПАЛА, ядро живо
//   затем редактор привет.txt как в 16d.
//
// ВАЖНО: диск теперь живой (16d) - привет.txt меняется редактором,
// поэтому тесты 16b/16c/16d НЕ сравнивают байты с эталоном, а
// проверяют СТРУКТУРУ (размер/блоки/битовая карта согласованы,
// ring3.bin присутствует). Полная проверка содержимого - на host'е
// против fixture.img (mkofs.py).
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
mod user;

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

/// Шестнадцатеричное (дампы адресов, слот print_hex).
fn kputhex(mut n: usize) {
    kputs("0x");
    let hex = b"0123456789ABCDEF";
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = hex[n & 0xF];
        n >>= 4;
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

// ---------- ScreenApi: слоты печати для user.rs (17a) ----------

// /'о' пропускается, '\n' переводит строку - контракт слотов print_*
fn api_out_cp866(bytes: &[u8]) {
    for &b in bytes {
        if b != b'\r' {
            kputc(b, ATTR_DEF);
        }
    }
}

static mut API_CONV: [u8; 512] = [0; 512];

fn api_out_utf8(bytes: &[u8]) {
    unsafe {
        // кусками по 512 байт исходника (кириллица = 2 байта UTF-8,
        // значит результат <= исходника - буфер не переполняется)
        for chunk in bytes.chunks(512) {
            let n = ofs::utf8_to_cp866(chunk, &mut *core::ptr::addr_of_mut!(API_CONV));
            api_out_cp866(&API_CONV[..n]);
        }
    }
}

fn api_out_uint(n: u64) {
    kputdec(n as usize);
}

fn api_out_int(n: i64) {
    if n < 0 {
        kputc(b'-', ATTR_DEF);
        kputdec((n as i128).unsigned_abs() as usize);
    } else {
        kputdec(n as usize);
    }
}

fn api_out_hex(n: u64) {
    kputhex(n as usize);
}

fn api_set_cursor(pos: usize) {
    kgoto(pos / COLS, pos % COLS);
    editor::hw_cursor(pos);
}

fn api_clear() {
    kclear();
}

fn api_fault(msg: &str) {
    kputs_c(msg, ATTR_ERR);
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

    // t1: IDENTIFY - диск отвечает; число LBA-секторов в словах 60/61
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

    // t2: LBA 0 - загрузочный сектор stage1: сигнатура 55AA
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

// ---------- тесты ОФС (16b, СТРУКТУРНЫЕ - 17a) ----------

// буфер сектора под содержимое файла
static mut FILE_BUF: [u16; 256] = [0; 256];

/// Байт j из FILE_BUF (u16-сектор, little-endian).
unsafe fn file_byte(j: usize) -> u8 {
    unsafe {
        let w = FILE_BUF[j >> 1];
        if j & 1 == 0 { (w & 0xFF) as u8 } else { (w >> 8) as u8 }
    }
}

const NAME_RING3: &str = "ring3.bin";
const NAME_PRIVET: &str = "привет.txt";

/// Число блоков файла по размеру записи.
fn blocks_of(size: u32) -> u32 {
    (size + 511) / 512
}

/// Первая структура 17a: тесты ОФС не зависят от содержимого диска
/// (привет.txt правится редактором, ring3.bin добавлен mkofs).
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

    // t2: таблица СТРУКТУРНО: 6 файлов, имена валидны, размеры и
    // блоки согласованы с битовой картой; обязательные - ring3.bin
    // (программа 17a) и привет.txt. ls на экран.
    let total = ofs::super_total_blocks();
    let mut count = 0usize;
    let mut sum_blocks = 0u32;
    let mut have_ring3 = false;
    let mut have_privet = false;
    let mut ring3_size = 0u32;
    let mut struct_ok = true;
    for i in 0..ofs::TABLE_ENTRIES {
        if ofs::entry_flags(i) != ofs::FLAG_FILE {
            continue;
        }
        let mut nm = [0u8; 48];
        let len = ofs::entry_name(i, &mut nm);
        let size = ofs::entry_size(i);
        let start = ofs::entry_start(i);
        // имя: до 47 байт, NUL внутри 48 (entry_name вернул < 48)
        struct_ok = struct_ok && len > 0 && len < 48 && nm[len] == 0;
        // размер и блоки: старт+блоки не вылезают за диск
        struct_ok = struct_ok && size > 0 && start + blocks_of(size) <= total;
        // битовая карта: все блоки файла заняты
        for b in start..start + blocks_of(size) {
            struct_ok = struct_ok && ofs::bitmap_bit(b) == 1;
        }
        sum_blocks += blocks_of(size);
        count += 1;
        if &nm[..len] == NAME_RING3.as_bytes() {
            have_ring3 = true;
            ring3_size = size;
        }
        if &nm[..len] == NAME_PRIVET.as_bytes() {
            have_privet = true;
        }
    }
    // ring3.bin: собран из ring3.asm, ~2.7 КиБ (диапазон - от запаса
    // на другие версии nasm)
    struct_ok = struct_ok && have_ring3 && ring3_size >= 2000 && ring3_size <= 4096;
    struct_ok = struct_ok && have_privet;
    let good = struct_ok && count == 6;
    if good {
        ok += 1;
        kputs_c("[16b] t2 tablica OK: ", ATTR_OK);
        kputdec(count);
        kputs(" fajlov (struktura + ring3.bin ");
        kputdec(ring3_size as usize);
        kputs(" bayt)\n");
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
        kputs(" fajlov, ring3=");
        kputdec(have_ring3 as usize);
        kputs(", privet=");
        kputdec(have_privet as usize);
        kputs("\n");
    }

    // t3: битовая карта согласована: сумма блоков файлов == занято
    let used = ofs::bitmap_used();
    let good = used == sum_blocks && used > 0;
    if good {
        ok += 1;
        kputs_c("[16b] t3 bitmap OK: ", ATTR_OK);
        kputdec(used as usize);
        kputs(" blokov zanyato\n");
    } else {
        kputs_c("[16b] t3 bitmap FAIL: used ", ATTR_ERR);
        kputdec(used as usize);
        kputs(", summa fajlov ");
        kputdec(sum_blocks as usize);
        kputs("\n");
    }

    // t4: содержимое привет.txt ЧИТАЕТСЯ (первый сектор на экран);
    // байты не сравниваются с эталоном - файл правит редактор
    let i = match ofs::ofs_find(NAME_PRIVET.as_bytes()) {
        Some(i) => i,
        None => {
            kputs_c("[16b] t4 privet FAIL: net zapisi\n", ATTR_ERR);
            return ok == 4;
        }
    };
    let size = ofs::entry_size(i);
    let rd =
        unsafe { ofs::ofs_read_file(ofs::entry_start(i), size, core::ptr::addr_of_mut!(FILE_BUF) as *mut u8, 512) };
    let shown = if size < 200 { size as usize } else { 200 };
    let mut readable = rd && size > 0;
    for j in 0..shown {
        let b = unsafe { file_byte(j) };
        // CP866-текст: печатные байты, \r/\n или пробел
        readable = readable
            && (b == b'\r' || b == b'\n' || (0x20..0xFF).contains(&b));
    }
    if readable {
        ok += 1;
        kputs_c("[16b] t4 privet.txt OK: ", ATTR_OK);
        kputdec(size as usize);
        kputs(" bayt: ");
        for j in 0..shown {
            let b = unsafe { file_byte(j) };
            match b {
                b'\r' | b'\n' => kputc(b' ', ATTR_DEF),
                b => kputc(b, ATTR_DEF),
            }
        }
        kputs("\n");
    } else {
        kputs_c("[16b] t4 privet.txt FAIL\n", ATTR_ERR);
    }

    ok == 4
}

// ---------- тесты клавиатуры и редактора (16c, структурные) ----------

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
    kbd::set_rus(false);
    if good {
        ok += 1;
        kputs_c("[16c] t1 kbd OK: z/ya, Caps=rus/lat, strelki\n", ATTR_OK);
    } else {
        kputs_c("[16c] t1 kbd FAIL\n", ATTR_ERR);
    }

    // t2: файл из ОФС открывается в буфере редактора целиком
    let i = match ofs::ofs_find(NAME_PRIVET.as_bytes()) {
        Some(i) => i,
        None => {
            kputs_c("[16c] t2 bufer FAIL: net privet.txt\n", ATTR_ERR);
            return ok == 3;
        }
    };
    let size = ofs::entry_size(i);
    let rd = unsafe {
        ofs::ofs_read_file(
            ofs::entry_start(i),
            size,
            core::ptr::addr_of_mut!(FILE_BUF) as *mut u8,
            512,
        )
    };
    let mut bytes = [0u8; 512];
    let cap = if (size as usize) < 512 { size as usize } else { 512 };
    for j in 0..cap {
        bytes[j] = unsafe { file_byte(j) };
    }
    let d = editor::EdDoc::open(&bytes[..cap]);
    let good = rd && size > 0 && size <= editor::ED_CAP as u32 && d.doc.len() == cap;
    if good {
        ok += 1;
        kputs_c("[16c] t2 bufer OK: privet.txt ", ATTR_OK);
        kputdec(size as usize);
        kputs(" bayt, strok ");
        kputdec(d.line_count());
        kputs("\n");
    } else {
        kputs_c("[16c] t2 bufer FAIL\n", ATTR_ERR);
    }

    // t3: отрисовка - '\r' невидим, первая строка совпадает с
    // началом файла, курсор в (1,0)
    let mut d = editor::EdDoc::open(&bytes[..cap]);
    // эталон первой строки: до первого '\n', без '\r'
    let nl = bytes[..cap].iter().position(|&b| b == b'\n').unwrap_or(cap);
    let want: Vec<u8> = bytes[..nl].iter().copied().filter(|&b| b != b'\r').collect();
    let rows = d.visible_rows();
    let good = rows.len() == editor::TEXT_ROWS
        && rows[0][..] == want[..]
        && d.cursor_pos() == (1, 0);
    if good {
        ok += 1;
        kputs_c("[16c] t3 otrisovka OK: \\r nevidim, kursor (1,0)\n", ATTR_OK);
    } else {
        kputs_c("[16c] t3 otrisovka FAIL\n", ATTR_ERR);
    }

    ok == 3
}

// ---------- тесты записи в ОФС (16d, динамические) ----------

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

/// Первый свободный блок битовой карты (для динамических ожиданий).
fn first_free_block() -> Option<u32> {
    let total = ofs::super_total_blocks();
    for b in 0..total {
        if ofs::bitmap_bit(b) == 0 {
            return Some(b);
        }
    }
    None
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
            kputs_c("[16d] t1 ata_write OK: LBA ", ATTR_OK);
            kputdec((dlba + 100) as usize);
            kputs(" zapis+chtenie\n");
        } else {
            kputs_c("[16d] t1 ata_write FAIL\n", ATTR_ERR);
        }
    }

    // t2: создать тест16д.tmp (100 байт) на первом свободном блоке,
    // вырастить до 618 байт (рост на месте), перечитать С ДИСКА
    // и сравнить байт-в-байт
    let used0 = ofs::bitmap_used();
    let ff = match first_free_block() {
        Some(b) => b,
        None => {
            kputs_c("[16d] t2 FAIL: disk polon\n", ATTR_ERR);
            return ok == 3;
        }
    };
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
    let mut good = s1 == Some(ff) && ofs::bitmap_used() == used0 + 1;
    if let Some(i) = ofs::ofs_find(NAME_SCRATCH.as_bytes()) {
        let mut nm = [0u8; 48];
        let len = ofs::entry_name(i, &mut nm);
        good = good
            && ofs::entry_size(i) == d1.len() as u32
            && ofs::entry_start(i) == ff
            && len == NAME_SCRATCH.len()
            && &nm[..len] == NAME_SCRATCH.as_bytes();
    } else {
        good = false;
    }
    // рост до 618: второй блок сразу за файлом
    let s2 = unsafe { ofs::ofs_save_file(NAME_SCRATCH.as_bytes(), d2.as_ptr(), d2.len()) };
    good = good && s2 == Some(ff) && ofs::bitmap_used() == used0 + 2;
    if let Some(i) = ofs::ofs_find(NAME_SCRATCH.as_bytes()) {
        good = good && ofs::entry_size(i) == d2.len() as u32 && ofs::entry_start(i) == ff;
    } else {
        good = false;
    }
    let rd = unsafe {
        ofs::ofs_read_file(ff, d2.len() as u32, core::ptr::addr_of_mut!(SAVE_BUF) as *mut u8, 1024)
    };
    good = good && rd;
    for j in 0..d2.len() {
        good = good && unsafe { save_byte(j) } == d2[j];
    }
    if good {
        ok += 1;
        kputs_c("[16d] t2 sohranenie+rost OK: ", ATTR_OK);
        kputdec(d2.len());
        kputs(" bayt, blok ");
        kputdec(ff as usize);
        kputs(" - ");
        kputdec((ff + 1) as usize);
        kputs(", perechitano s diska\n");
    } else {
        kputs_c("[16d] t2 sohranenie+rost FAIL\n", ATTR_ERR);
    }

    // t3: ужать до 20 байт (хвост сектора - нули), удалить файл и
    // убедиться, что диск вернулся к исходному: повтор тестов 16b
    let s3 = unsafe { ofs::ofs_save_file(NAME_SCRATCH.as_bytes(), d1.as_ptr(), 20) };
    let mut good = s3 == Some(ff) && ofs::bitmap_used() == used0 + 1;
    // сырое чтение блока: 20 байтов данных, дальше - нули
    let rd =
        unsafe { ata::ata_read_sectors(dlba + ff, 1, core::ptr::addr_of_mut!(SAVE_BUF) as *mut u8) };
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
        && ofs::bitmap_used() == used0
        && ofs::bitmap_bit(ff) == 0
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

// ---------- тесты ring 3 (17a) ----------

/// Читает файл из ОФС в Vec (для запуска в ring 3).
unsafe fn read_ofs_file(name: &str) -> Option<Vec<u8>> {
    let i = ofs::ofs_find(name.as_bytes())?;
    let size = ofs::entry_size(i) as usize;
    if size == 0 || size as u64 > user::PROG_MAX {
        return None;
    }
    let mut v: Vec<u8> = Vec::new();
    v.resize(((size + 511) / 512) * 512, 0);
    if unsafe { ofs::ofs_read_file(ofs::entry_start(i), size as u32, v.as_mut_ptr(), v.len()) } {
        v.truncate(size);
        Some(v)
    } else {
        None
    }
}

fn tests_17a() -> (bool, bool) {
    // t2: запуск ring3.bin в КОЛЬЦЕ 3 (программа сама печатает,
    // ждёт Enter через ABI и выходит с кодом 42)
    kputs_c("[17a] t2: zapusk ring3.bin v ring 3...\n", ATTR_DEF);
    kbd::set_rus(false);
    let mut ok = true;
    let bytes = match unsafe { read_ofs_file(NAME_RING3) } {
        Some(b) => b,
        None => {
            kputs_c("[17a] t2 FAIL: ring3.bin ne chitayetsya\n", ATTR_ERR);
            return (false, false);
        }
    };
    let r = unsafe { user::launch(&bytes) };
    match r {
        user::LaunchResult::Exited(42) => {
            kputs_c("[17a] t2 ring3 OK: vyhod 42, yadro zhivo (ring 0)\n", ATTR_OK);
        }
        user::LaunchResult::Exited(code) => {
            ok = false;
            kputs_c("[17a] t2 FAIL: kod vyhoda ", ATTR_ERR);
            kputdec(code as usize);
            kputs(" (ozhidalos 42)\n");
        }
        user::LaunchResult::Faulted(v, _, _) => {
            ok = false;
            kputs_c("[17a] t2 FAIL: programma upala (", ATTR_ERR);
            kputdec(v as usize);
            kputs(")\n");
        }
        user::LaunchResult::Killed(slot, addr) => {
            ok = false;
            kputs_c("[17a] t2 FAIL: ubita, slot ", ATTR_ERR);
            kputdec(slot as usize);
            kputs(" addr ");
            kputhex(addr as usize);
            kputs("\n");
        }
        user::LaunchResult::NotLoaded(w) => {
            ok = false;
            kputs_c("[17a] t2 FAIL: ne zagruzhena (", ATTR_ERR);
            kputs(w);
            kputs(")\n");
        }
    }

    // t3: критерий дорожной карты (стадия 13): данные как код ->
    // падение программы при ЖИВОМ ядре
    kputs_c("[17a] t3: privet.txt kak kod - ozhidayetsya padenie...\n", ATTR_DEF);
    let ok3;
    let bytes = match unsafe { read_ofs_file(NAME_PRIVET) } {
        Some(b) => b,
        None => {
            kputs_c("[17a] t3 FAIL: privet.txt ne chitayetsya\n", ATTR_ERR);
            return (ok, false);
        }
    };
    let r = unsafe { user::launch(&bytes) };
    match r {
        user::LaunchResult::Faulted(v, err, rip) => {
            kputs_utf8("Программа упала (исключение ");
            kputdec(v as usize);
            kputs(" - ");
            kputs(user::fault_name(v));
            kputs(", err ");
            kputhex(err as usize);
            kputs(", rip ");
            kputhex(rip as usize);
            kputs_utf8("), ядро живо\n");
            kputs_c("[17a] t3 zashchita OK: danuue kak kod ne valit yadro\n", ATTR_OK);
            ok3 = true;
        }
        user::LaunchResult::Exited(code) => {
            ok3 = false;
            kputs_c("[17a] t3 FAIL: programma ZAVERSHILAS (kod ", ATTR_ERR);
            kputdec(code as usize);
            kputs(") - zashchity net\n");
        }
        user::LaunchResult::Killed(slot, _) => {
            ok3 = false;
            kputs_c("[17a] t3 FAIL: ubita yaadrom, slot ", ATTR_ERR);
            kputdec(slot as usize);
            kputs("\n");
        }
        user::LaunchResult::NotLoaded(w) => {
            ok3 = false;
            kputs_c("[17a] t3 FAIL: ne zagruzhena (", ATTR_ERR);
            kputs(w);
            kputs(")\n");
        }
    }
    (ok, ok3)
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
    kputs("OSIRIS 17a: ring 3 + ABI v3 (INT 0x30)\n");

    // экран для слотов ABI - ДО защиты (дамп падения ядра уже работает)
    user::set_screen_api(user::ScreenApi {
        out_cp866: api_out_cp866,
        out_utf8: api_out_utf8,
        out_uint: api_out_uint,
        out_int: api_out_int,
        out_hex: api_out_hex,
        set_cursor: api_set_cursor,
        clear: api_clear,
        fault: api_fault,
    });

    // --- 17a t1: GDT/TSS/IDT - ДО всех тестов: любое падение ядра
    // теперь дамп, а не перезагрузка ---
    let okprot = user::init_protection();
    let oktables = user::tables_sane();
    kputs_c("[17a] t1: ", if okprot { ATTR_OK } else { ATTR_ERR });
    kputs_c("init_protection=", if okprot { ATTR_OK } else { ATTR_ERR });
    kputc(b'0' + okprot as u8, if okprot { ATTR_OK } else { ATTR_ERR });
    kputs_c(" tables_sane=", if oktables { ATTR_OK } else { ATTR_ERR });
    kputc(b'0' + oktables as u8, if oktables { ATTR_OK } else { ATTR_ERR });
    kputs_c(
        if okprot && oktables {
            " zashchita OK: GDT/TSS/IDT, str 0x28, sgdt/sidt nashe\n"
        } else {
            " zashchita FAIL\n"
        },
        if okprot && oktables { ATTR_OK } else { ATTR_ERR },
    );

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

    // --- ОФС (16b, структурные) ---
    let okofs = tests_16b();
    kputs_c(
        if okofs { "16b: ofs 4/4 OK (struktura zhivogo diska)\n" } else { "16b: ofs FAIL - sm. stroki vyshe\n" },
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

    // --- ring 3 (17a t2/t3): программа печатает, ждёт Enter, exit 42;
    //     затем данные-как-код падают, ядро живо ---
    let (okt2, okt3) = tests_17a();
    let ok17a = okprot && okt2 && okt3;
    kputs_c(
        if ok17a { "17a: ring 3 3/3 OK (zashchita, ABI, izolyaciya)\n" } else { "17a: FAIL - sm. stroki vyshe\n" },
        if ok17a { ATTR_OK } else { ATTR_ERR },
    );

    // --- интерактивный редактор (привет.txt, Esc-S пишет в ОФС) ---
    let (changed, saves) = run_editor();

    kclear();
    kputs_utf8("Редактор закрыт - ядро живо (17a: ring 3 работает)\n");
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
