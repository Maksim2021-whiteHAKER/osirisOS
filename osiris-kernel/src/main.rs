// osiris-kernel/src/main.rs - этап 16b: парсер ОФС (суперблок,
// таблица файлов, битмап, чтение файла) + регрессия 15c/16a.
// Ожидаемый вывод в QEMU:
//   15c: kucha 7/7 OK
//   16a: ata 3/3 OK
//   16b: ofs 4/4 OK + ls 5 файлов + содержимое привет.txt
#![no_std]
#![no_main]
// alloc_error_handler на свежем Rust (>= 1.68) не нужен - есть
// дефолтный OOM-handler. Если компилятор попросит - верни
// #![feature(alloc_error_handler)] и добавь handler из истории.

extern crate alloc;
mod allocator;
mod ata;
mod ofs;

use alloc::{boxed::Box, string::String, vec::Vec};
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

// ---------- тесты ОФС (16b) ----------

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

// ---------- точка входа ----------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // куча - ДО любых Box/Vec/String
    allocator::init_heap();

    kclear();
    kputs("OSIRIS 16b: OFS + ATA-PIO + kucha\n");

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
    kputs("\n");
    kputs_c(
        if okofs { "16b: ofs 4/4 OK\n" } else { "16b: ofs FAIL - sm. stroki vyshe\n" },
        if okofs { ATTR_OK } else { ATTR_ERR },
    );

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
