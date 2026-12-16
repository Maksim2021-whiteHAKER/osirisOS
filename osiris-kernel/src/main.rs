// osiris-kernel/src/main.rs - этап 18в: вытесняющая многозадачность.
// На 18б (кооперативный yield + личные CR3) добавлен ТАЙМЕР:
// remap PIC (IRQ0 -> вектор 0x20), PIT канал 0 на 100 Гц, IF=1
// (инициализируется ДО всех тестов - тики идут и в ядро, где
// обработчик только EOI + счётчик, никаких гонок на PCB/экране).
// Процессы в ring 3 живут с IF=1 (enter_user / synthetic_ctx:
// rflags = 0x202) и вытесняются тиком: контекст в PCB, Ready-сосед
// получает CPU (тот же механизм, что у yield, без семантики
// syscall'а). Слот 9 S_UPTIME теперь возвращает тики (~10 мс).
// ЯДРО ОСТАЁТСЯ НА 0x200000 (не-PIC: абсолютные
// ссылки не позволяют байтовую релокацию - проверено, копия на
// 0x100000 вешала ядро до первой печати); изоляция ring 3 -
// ПАЙДЖИНГОМ ПРОЦЕССОВ: КАЖДЫЙ запуск (и одиночный run, и run A B)
// идёт в СОБСТВЕННОЙ таблице страниц (build_proc_table): PD[1]
// разбивается на 4K-страницы - образ ядра 0x200000-0x21E000
// supervisor-identity (ring 3 не может ни читать, ни писать),
// пользовательская зона 0x300000-0x400000 - личные страницы процесса
// (U/S) на физический 2MiB-фрейм с 0x400000. Программы линкуются
// на 0x300000 ([org 0x300000]). `run A B` запускает ДВЕ программы,
// второй - синтетический контекст. Слот 16 ABI v6 - yield: сохранение
// 22-qword Frame в PCB, планировщик round-robin, переключение CR3;
// выход/падение с живыми соседями передаёт CPU следующему, последний
// уходит в ядро (CR3
// ядра восстановит leave_task). Аргументы слота 14 - ЛИЧНЫЕ (в PCB).
// Одиночный run работает как в 17d-18a (identity, холостой yield).
// После авто-тестов ядро НЕ останавливается в hlt, а даёт промпт
// osiris>: ls/run/ps/edit/type/del/kucha/cls/ver/help.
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
//   17a: ring 3 3/3 OK (zashchita, ABI, izolyaciya)
//   18a: protsessy 3/3 OK (tablica, pid, perepolnenie)
//   [18b] t1..t3 (dvoe.bin: yield, изоляция смерти, холостой yield)
//   18b: mnohozadachnost 3/3 OK (yield, cr3, izolyaciya)
//   [18v] t1 (spin.bin без yield: доживает при вытеснении),
//         t2 (spin+spin: round-robin IRQ0), t3 (spin+dvoe: смесь)
//   18v: vytesnenie 3/3 OK (pit, irq0, kvant)
//   18v: obolochka gotova (help - komandy, ps - processy)
//   osiris> _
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
mod procs;
mod user;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::panic::PanicInfo;

/// Заголовок ядра: stage2 читает 16 байт @ LBA 16 и делает jmp [0x20008].
/// size @4 пропатчит deploy.ps1.
/// 17c-фикс: вход через user::asm_start - stage2 отдаёт управление
/// со своим невыровненным RSP, из-за чего первый movaps в Rust-коде
/// ловил #GP(0). asm_start переключает ядро на СВОЙ выровненный стек.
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
    entry_point: user::asm_start,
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
    editor::hw_cursor(0);
    put_cell(2, b'2', 0x0F); // 17c-диагностика: "2" = kclear дошёл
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
        // 17c: мигающий курсор всегда на месте вывода (иначе после
        // слота 11 ring 3 он "залипает" на чужой позиции)
        editor::hw_cursor(CUR);
    }
}

fn kputs_c(s: &str, attr: u8) {
    for b in s.bytes() {
        kputc(b, attr);
    }
}

fn kputs(s: &str) {
    put_cell(4, b'3', 0x0F); // 17c-диагностика: "3" = kputs жив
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
    unsafe {
        CUR = row * COLS + col;
        editor::hw_cursor(CUR); // 17c: синхронно с аппаратным
    }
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

    // t2: таблица СТРУКТУРНО: имена валидны, размеры и блоки
    // согласованы с битовой картой; обязательные - ring3.bin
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
    // 17d: fsroot расширяемый - пользователь кладёт свои файлы
    // (тестовый "my file.txt" для кавычек и т.п.), число файлов
    // больше не константа; struct_ok уже требует ring3.bin и
    // привет.txt. Прогон 17d с 7 файлами: count==6 был ложным FAIL.
    let good = struct_ok && count >= 2;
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

/// 18a: полный цикл запуска программы в ring 3 - регистрация процесса
/// (procs::spawn), подготовка слотов запуска (база курсора 17c,
/// аргументы 17d), launch и finish в таблице. Возвращает (PID,
/// результат); PID 0 = таблица полна, запуск не выполнялся.
/// Код в PCB: Exited - код выхода, Faulted - вектор исключения,
/// Killed - слот kill, NotLoaded - 0.
unsafe fn run_pid(name: &[u8], bytes: &[u8], args: &[u8]) -> (u32, user::LaunchResult) {
    let pid = procs::spawn(name, args.len());
    if pid == 0 {
        return (0, user::LaunchResult::NotLoaded("tablica polna"));
    }
    // 17c: граница слота set_cursor - стартовая позиция программы
    user::set_launch_base(unsafe { CUR });
    // 17d: строка аргументов для слота 14 (пустая -> слот вернёт 0)
    user::set_launch_args(args);
    let r = unsafe { user::launch(bytes) };
    let (ok, code) = match r {
        user::LaunchResult::Exited(c) => (true, c as u32),
        user::LaunchResult::Faulted(v, _, _) => (false, v as u32),
        user::LaunchResult::Killed(s, _) => (false, s as u32),
        user::LaunchResult::NotLoaded(_) => (false, 0),
    };
    procs::finish(pid, ok, code);
    (pid, r)
}

/// Читает файл из ОФС в Vec (для запуска в ring 3). Гард кучи (17b):
/// буфер живёт в куче 64 КиБ - файл больше свободной кучи -> None
/// (иначе OOM-паника ядра на Vec::resize; в 17a файлы были малы и
/// путь не срабатывал, оболочка `run` добирается до любых файлов).
unsafe fn read_ofs_file(name: &[u8]) -> Option<Vec<u8>> {
    let i = ofs::ofs_find(name)?;
    let size = ofs::entry_size(i) as usize;
    if size == 0 || size as u64 > user::PROG_MAX {
        return None;
    }
    let buf_len = ((size + 511) / 512) * 512;
    if buf_len > allocator::heap_free() {
        return None;
    }
    let mut v: Vec<u8> = Vec::new();
    v.resize(buf_len, 0);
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
    let bytes = match unsafe { read_ofs_file(NAME_RING3.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c("[17a] t2 FAIL: ring3.bin ne chitayetsya\n", ATTR_ERR);
            return (false, false);
        }
    };
    let (_, r) = unsafe { run_pid(NAME_RING3.as_bytes(), &bytes, b"") };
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
    let bytes = match unsafe { read_ofs_file(NAME_PRIVET.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c("[17a] t3 FAIL: privet.txt ne chitayetsya\n", ATTR_ERR);
            return (ok, false);
        }
    };
    let (_, r) = unsafe { run_pid(NAME_PRIVET.as_bytes(), &bytes, b"") };
    match r {
        user::LaunchResult::Faulted(v, err, rip) => {
            print_fault(v, err, rip);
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

// ---------- таблица процессов (18a) ----------

/// Чистые проверки таблицы БЕЗ новых запусков ring 3: t1 сверяет
/// записи, оставленные тестами 17a (t2 -> Exited 42 = PID 1, t3 ->
/// Failed = PID 2); t2 - монотонность PID и переиспользование слотов;
/// t3 - отказ при полной таблице (8 Run -> девятый spawn = 0).
fn tests_18a() -> bool {
    let mut ok = true;

    // t1: таблица после 17a: PID 1 завершился кодом 42, PID 2 упал,
    // исполняющихся нет
    kputs_c("[18a] t1: tablitsa posle 17a (Exited 42 + Failed)... ", ATTR_DEF);
    let t1 = procs::state_at(0) == procs::PState::Exited
        && procs::pid_at(0) == 1
        && procs::exit_code_at(0) == 42
        && procs::state_at(1) == procs::PState::Failed
        && procs::pid_at(1) == 2
        && procs::current_pid() == 0
        && procs::used_slots() == 2;
    kputs_c(if t1 { "OK\n" } else { "FAIL\n" }, if t1 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t1;

    // t2: 10 spawn/finish подряд: PID монотонно растёт (3..12, история
    // не переиспользуется), слотов не больше 8
    kputs_c("[18a] t2: 10x spawn/finish: pid monotonen, sloty <= 8... ", ATTR_DEF);
    let mut t2 = true;
    let mut last = 0;
    for _ in 0..10 {
        let pid = procs::spawn(b"18a-t.bin", 0);
        t2 = t2 && pid > last && pid != 0;
        last = pid;
        t2 = t2 && procs::finish(pid, true, 7);
    }
    t2 = t2 && procs::used_slots() == 8 && procs::current_pid() == 0;
    kputs_c(if t2 { "OK\n" } else { "FAIL\n" }, if t2 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t2;

    // t3: переполнение - 8 spawn БЕЗ finish: все слоты Run, девятый
    // spawn получает отказ (0). После проверки каждый процесс
    // завершается - таблица снова осмысленна для ps.
    kputs_c("[18a] t3: 8 Run -> 9-y spawn = 0 (otkaz)... ", ATTR_DEF);
    let mut t3 = true;
    let mut pids = [0u32; procs::MAX_PROC];
    for k in 0..procs::MAX_PROC {
        pids[k] = procs::spawn(b"18a-r.bin", 0);
        t3 = t3 && pids[k] == last + 1 + k as u32;
    }
    t3 = t3 && procs::used_slots() == 8;
    t3 = t3 && procs::current_pid() == pids[procs::MAX_PROC - 1];
    t3 = t3 && procs::spawn(b"18a-r.bin", 0) == 0;
    for k in 0..procs::MAX_PROC {
        t3 = t3 && procs::finish(pids[k], true, 0);
    }
    t3 = t3 && procs::current_pid() == 0;
    kputs_c(if t3 { "OK\n" } else { "FAIL\n" }, if t3 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t3;

    ok
}

// ---------- многозадачность (18б) ----------

const NAME_DVOE: &str = "dvoe.bin";

/// PCB-проверки по PID: Exited с кодом / Failed.
fn proc_exited(pid: u32, code: u32) -> bool {
    match procs::slot_by_pid(pid) {
        Some(s) => {
            procs::state_at(s) == procs::PState::Exited && procs::exit_code_at(s) == code
        }
        None => false,
    }
}

fn proc_failed(pid: u32) -> bool {
    match procs::slot_by_pid(pid) {
        Some(s) => procs::state_at(s) == procs::PState::Failed,
        None => false,
    }
}

// ---------- вытесняющая многозадачность (18в) ----------

const NAME_SPIN: &str = "spin.bin";

/// t1: один spin.bin - программа крутится БЕЗ yield (между кругами
/// чистый busy-loop, единственные INT 0x30 - печать): дойти до
/// выхода она может только если таймер вытесняет и возвращает ей
/// CPU; проверяем код 5 и рост счётчика тиков за время запуска.
/// t2: spin + spin - оба доживают до выхода при взаимном вытеснении
/// (round-robin по IRQ0). t3: spin + dvoe.bin - смесь вытесняемого
/// и кооперативного (yield) процессов, оба до конца. spin.bin нет
/// в ОФС - все три пропускаются (не FAIL).
fn tests_18v() -> bool {
    let bytes = match unsafe { read_ofs_file(NAME_SPIN.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c(
                "[18v] spin.bin net v OFS - propusk (nasm spin.asm, mkofs fsroot)\n",
                ATTR_DEF,
            );
            return true;
        }
    };
    let mut ok = true;

    // t1: один spin.bin - доживает только при вытеснении
    kputs_c("[18v] t1: spin.bin (bez yield, vytesnenie)... ", ATTR_DEF);
    let t0 = user::timer_ticks();
    let (pid1, r1) = unsafe { run_pid(NAME_SPIN.as_bytes(), &bytes, b"") };
    let t1 = pid1 != 0
        && matches!(r1, user::LaunchResult::Exited(5))
        && user::timer_ticks() > t0;
    kputs_c(if t1 { "OK\n" } else { "FAIL\n" }, if t1 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t1;

    // t2: spin + spin - взаимное вытеснение, оба доходят до выхода
    kputs_c("[18v] t2: spin.bin + spin.bin (round-robin irq0)... ", ATTR_DEF);
    let t0 = user::timer_ticks();
    let b2 = bytes.clone();
    let (pid2, pid3, _) = unsafe {
        user::launch_multi(
            NAME_SPIN.as_bytes(),
            &bytes,
            b"",
            NAME_SPIN.as_bytes(),
            &b2,
            b"",
        )
    };
    let t2 = pid2 != 0
        && pid3 != 0
        && proc_exited(pid2, 5)
        && proc_exited(pid3, 5)
        && user::timer_ticks() > t0;
    kputs_c(if t2 { "OK\n" } else { "FAIL\n" }, if t2 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t2;

    // t3: вытесняемый (spin) + кооперативный (dvoe, yield) - оба до конца
    kputs_c("[18v] t3: spin.bin + dvoe.bin (smes' yield i irq0)... ", ATTR_DEF);
    let dvoe = match unsafe { read_ofs_file(NAME_DVOE.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c("dvoe.bin ne chitayetsya - FAIL\n", ATTR_ERR);
            return false;
        }
    };
    let (pid4, pid5, _) = unsafe {
        user::launch_multi(
            NAME_SPIN.as_bytes(),
            &bytes,
            b"",
            NAME_DVOE.as_bytes(),
            &dvoe,
            b"",
        )
    };
    let t3 = pid4 != 0 && pid5 != 0 && proc_exited(pid4, 5) && proc_exited(pid5, 5);
    kputs_c(if t3 { "OK\n" } else { "FAIL\n" }, if t3 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t3;

    ok
}

// ---------- 18б: кооперативная многозадачность ----------

/// t1: две копии dvoe.bin - yield чередует процессы, обе доходят до
/// выхода с кодом 5. t2: dvoe.bin + привет.txt - привет.txt падает
/// сразу (данные как код, #UD), dvoe доживает до выхода: изоляция
/// смерти одного процесса от другого. t3: одиночный dvoe.bin -
/// холостой yield (Ready нет) не ломает одиночный запуск.
/// dvoe.bin нет в ОФС - все три пропускаются (не FAIL).
fn tests_18b() -> bool {
    let bytes = match unsafe { read_ofs_file(NAME_DVOE.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c("[18b] dvoe.bin net v OFS - propusk (mkofs fsroot)\n", ATTR_DEF);
            return true;
        }
    };
    let mut ok = true;

    // t1: две копии dvoe.bin с yield
    kputs_c("[18b] t1: dvoe.bin + dvoe.bin (yield, cr3)... ", ATTR_DEF);
    let b2 = bytes.clone();
    let (pid1, pid2, _) = unsafe {
        user::launch_multi(
            NAME_DVOE.as_bytes(),
            &bytes,
            b"",
            NAME_DVOE.as_bytes(),
            &b2,
            b"",
        )
    };
    let t1 = pid1 != 0 && pid2 != 0 && proc_exited(pid1, 5) && proc_exited(pid2, 5);
    kputs_c(if t1 { "OK\n" } else { "FAIL\n" }, if t1 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t1;

    // t2: dvoe.bin + привет.txt - смерть одного не мешает другому
    kputs_c("[18b] t2: dvoe.bin + privet.txt (izolyaciya smerti)... ", ATTR_DEF);
    let bp = match unsafe { read_ofs_file(NAME_PRIVET.as_bytes()) } {
        Some(b) => b,
        None => {
            kputs_c("privet.txt ne chitayetsya - FAIL\n", ATTR_ERR);
            return false;
        }
    };
    let (pid3, pid4, _) = unsafe {
        user::launch_multi(
            NAME_DVOE.as_bytes(),
            &bytes,
            b"",
            NAME_PRIVET.as_bytes(),
            &bp,
            b"",
        )
    };
    let t2 = pid3 != 0 && pid4 != 0 && proc_exited(pid3, 5) && proc_failed(pid4);
    kputs_c(if t2 { "OK\n" } else { "FAIL\n" }, if t2 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t2;

    // t3: одиночный dvoe.bin - холостой yield
    kputs_c("[18b] t3: odin dvoe.bin (holostoy yield)... ", ATTR_DEF);
    let (_, r) = unsafe { run_pid(NAME_DVOE.as_bytes(), &bytes, b"") };
    let t3 = matches!(r, user::LaunchResult::Exited(5));
    kputs_c(if t3 { "OK\n" } else { "FAIL\n" }, if t3 { ATTR_OK } else { ATTR_ERR });
    ok = ok && t3;

    ok
}

// ---------- интерактивный редактор ----------

fn draw_editor(d: &mut editor::EdDoc, hint: &str, title: &[u8]) {
    kclear();
    // шапка (строка 0): имя файла передаёт оболочка (CP866)
    kgoto(0, 0);
    kputs_utf8("Осирис-редактор: ");
    kputs_cp866(title);
    kputs_utf8("   Esc-меню\n");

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

/// Открывает файл из ОФС (по имени, блок берётся из таблицы) и крутит
/// цикл ввода. name - UTF-8 имя (ofs_find/ofs_save_file), title -
/// CP866 имя для шапки. Файла нет -> пустой документ (сохранение
/// создаст запись). Возвращает (есть несохранённые правки, число
/// сохранений за сеанс).
fn run_editor(name: &[u8], title: &[u8]) -> (bool, usize) {
    kbd::set_rus(false); // редактор стартует по-английски (как этап 14)

    // чтение файла из ОФС по имени (16d: не хардкод блока)
    let mut d = editor::EdDoc::new();
    if let Some(i) = ofs::ofs_find(name) {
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
    draw_editor(&mut d, "", title);
    loop {
        let k = kbd::kbd_read_key();
        if k == 0 {
            continue; // опрос без IDT: busy-loop, как os_read_key в edit.c
        }
        if k == kbd::KEY_ESC {
            draw_editor(&mut d, "Esc: S/ы - сохранить в ОФС, Q/й - выйти без сохранения", title);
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
                    match unsafe { ofs::ofs_save_file(name, d.doc.as_ptr(), d.doc.len()) } {
                        Some(start) => {
                            d.mark_saved();
                            saves += 1;
                            let msg = format!(
                                "Сохранено в ОФС: {} байт, блок {} (любая клавиша)",
                                d.doc.len(),
                                start
                            );
                            draw_editor(&mut d, &msg, title);
                        }
                        None => {
                            draw_editor(&mut d, "ОШИБКА сохранения в ОФС (любая клавиша)", title);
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
            draw_editor(&mut d, "", title);
            continue;
        }
        d.key(k);
        draw_editor(&mut d, "", title);
    }
}

// ---------- оболочка (17b) ----------

const LINE_CAP: usize = 60;

/// Дамп падения программы (общий для t3 и оболочки).
fn print_fault(v: u64, err: u64, rip: u64) {
    kputs_utf8("Программа упала (исключение ");
    kputdec(v as usize);
    kputs(" - ");
    kputs(user::fault_name(v));
    kputs(", err ");
    kputhex(err as usize);
    kputs(", rip ");
    kputhex(rip as usize);
    kputs_utf8("), ядро живо\n");
}

/// Строка с клавиатуры: опрос kbd (без прерываний), эхо на экран,
/// Backspace стирает символ. Enter (или переполнение) -> длина.
/// Печатные байты приходят как CP866 (декодер 16c).
/// Ввод строки с редактированием (17c): позиция вставки cur 0..=n,
/// стрелки Left/Right/Home/End/Del, backspace - всё с живым
/// аппаратным курсором (мигающий всегда на месте вставки).
/// Стартовая позиция на экране = CUR на входе (хвост промпта).
fn read_line(buf: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut cur = 0usize;
    let start = unsafe { CUR };
    loop {
        let k = kbd::kbd_read_key();
        if k == 0 {
            continue;
        }
        if k == kbd::KEY_ENTER {
            unsafe {
                CUR = start + n;
                clr_eol();
                editor::hw_cursor(CUR);
            }
            return n;
        }
        if k == kbd::KEY_BACKSPACE {
            if cur > 0 {
                for i in cur - 1..n {
                    buf[i] = buf[i + 1];
                }
                n -= 1;
                cur -= 1;
                redraw_line(start, buf, n, cur);
            }
            continue;
        }
        if k == kbd::KEY_LEFT && cur > 0 {
            cur -= 1;
            unsafe {
                CUR = start + cur;
                editor::hw_cursor(CUR);
            }
            continue;
        }
        if k == kbd::KEY_RIGHT && cur < n {
            cur += 1;
            unsafe {
                CUR = start + cur;
                editor::hw_cursor(CUR);
            }
            continue;
        }
        if k == kbd::KEY_HOME {
            cur = 0;
            unsafe {
                CUR = start;
                editor::hw_cursor(CUR);
            }
            continue;
        }
        if k == kbd::KEY_END {
            cur = n;
            unsafe {
                CUR = start + n;
                editor::hw_cursor(CUR);
            }
            continue;
        }
        if k == kbd::KEY_DELETE && cur < n {
            for i in cur..n - 1 {
                buf[i] = buf[i + 1];
            }
            n -= 1;
            redraw_line(start, buf, n, cur);
            continue;
        }
        // печатаемый символ: ВСТАВКА на позицию cur (редактирование
        // середины строки), затирание хвоста за n - пробелом
        if k > 0 && n < buf.len() {
            for i in (cur..n).rev() {
                buf[i + 1] = buf[i];
            }
            buf[cur] = k as u8;
            n += 1;
            cur += 1;
            redraw_line(start, buf, n, cur);
        }
    }
}

/// Стирает ячейки экрана от CUR до конца текущей строки (пробелы),
/// не трогая CUR и аппаратный курсор. Гасит "визуальный мусор":
/// остатки более длинных строк (эхо, вывод программ) справа.
fn clr_eol() {
    unsafe {
        let row = CUR / COLS;
        let c0 = CUR % COLS;
        for c in c0..COLS {
            put_cell(row * COLS + c, b' ', ATTR_DEF);
        }
    }
}

/// Перерисовка введённой строки от start: n символов, хвост строки
/// экрана ЗАТИРАЕТСЯ ДО КОНЦА (не один пробел: иначе остатки более
/// длинных прошлых строк выглядят живым текстом, которого в буфере
/// нет), аппаратный курсор - на позицию вставки cur.
fn redraw_line(start: usize, buf: &[u8], n: usize, cur: usize) {
    unsafe {
        let last = COLS * ROWS;
        let row_end = ((start / COLS + 1) * COLS).min(last);
        for i in 0..n {
            if start + i >= last {
                break;
            }
            put_cell(start + i, buf[i], ATTR_DEF);
        }
        for i in start + n..row_end {
            put_cell(i, b' ', ATTR_DEF);
        }
        CUR = start + cur;
        editor::hw_cursor(CUR);
    }
}

fn cmd_help() {
    kputs_utf8("команды:\n");
    kputs_utf8("  ls            список файлов ОФС\n");
    kputs_utf8("  run <файл> [аргументы]   программа в ring 3 (слот 14)\n");
    kputs_utf8("  run A B       две программы с yield (18б, A и B - файлы)\n");
    kputs_utf8("  ps            таблица процессов (PID, состояние)\n");
    kputs_utf8("  edit <файл>   редактор (без имени - привет.txt)\n");
    kputs_utf8("  type <файл>   показать содержимое файла\n");
    kputs_utf8("  del <файл>    удалить файл\n");
    kputs_utf8("  kucha         куча + свободные блоки ОФС\n");
    kputs_utf8("  cls           очистить экран\n");
    kputs_utf8("  ver           версия\n");
    kputs_utf8("  help          эта справка\n");
    kputs_utf8("имя файла с пробелами - в кавычках: type \"мой файл.txt\"\n");
}

fn cmd_ls() {
    let mut count = 0usize;
    for i in 0..ofs::TABLE_ENTRIES {
        if ofs::entry_flags(i) != ofs::FLAG_FILE {
            continue;
        }
        let mut nm = [0u8; 48];
        let len = ofs::entry_name(i, &mut nm);
        let mut nm8 = [0u8; 48];
        let n8 = ofs::utf8_to_cp866(&nm[..len], &mut nm8);
        kputs_cp866(&nm8[..n8]);
        let mut pad = n8;
        while pad < 14 {
            kputc(b' ', ATTR_DEF);
            pad += 1;
        }
        kputdec(ofs::entry_size(i) as usize);
        kputs(" bayt, blok ");
        kputdec(ofs::entry_start(i) as usize);
        kputs("\n");
        count += 1;
    }
    kputs_utf8("файлов: ");
    kputdec(count);
    kputs("\n");
}

/// run <файл> [аргументы]: ЛЮБОЙ файл ОФС в кольце 3. Имя файла может
/// быть в кавычках (имена с пробелами), всё после имени передаётся
/// программе через слот 14 (S_GET_ARGS). Возврат в промпт после
/// выхода/падения - клавиатура переживает ring 3.
fn cmd_run(arg: &[u8]) {
    if arg.is_empty() {
        kputs_utf8("использование: run <файл> [аргументы] (ls - список)\n");
        return;
    }
    // 17d: кавычки - имя с пробелами; хвост после имени - аргументы
    let (narg, run_args) = match ofs::split_arg(arg) {
        Ok(r) => r,
        Err(e) => {
            kputs_utf8(e);
            kputs("\n");
            return;
        }
    };
    let name = match ofs::arg_to_name(narg) {
        Some(n) => n,
        None => {
            kputs_utf8("имя пустое или длиннее 47 байт\n");
            return;
        }
    };
    // предварительные гарды - с понятными сообщениями (точные те же,
    // что внутри read_ofs_file)
    let i = match ofs::ofs_find(&name) {
        Some(i) => i,
        None => {
            kputs_utf8("файл не найден: ");
            kputs_cp866(arg);
            kputs("\n");
            return;
        }
    };
    // 18б: `run A B` - ДВЕ программы с yield (A и B - файлы ОФС).
    // Хвост после первого имени похож на файл -> второй запуск:
    // "run dvoe.bin dvoe.bin". Не файл (например "привет, мир") -
    // обычные аргументы одной программы (17d), как раньше.
    if !run_args.is_empty() {
        if let Ok((narg2, _)) = ofs::split_arg(run_args) {
            if let Some(n2) = ofs::arg_to_name(narg2) {
                if ofs::ofs_find(&n2).is_some() {
                    cmd_run_two(&name, &n2);
                    return;
                }
            }
        }
    }
    let size = ofs::entry_size(i);
    let buf_len = ((size + 511) / 512) * 512;
    if size == 0 {
        kputs_utf8("пустой файл - запускать нечего\n");
        return;
    }
    if size as u64 > user::PROG_MAX || buf_len as usize > allocator::heap_free() {
        kputs_utf8("файл слишком большой для запуска (лимит кучи/программы)\n");
        return;
    }
    let bytes = match unsafe { read_ofs_file(&name) } {
        Some(b) => b,
        None => {
            kputs_utf8("ошибка чтения с диска\n");
            return;
        }
    };
    kbd::set_rus(false);
    // 18a: запуск через таблицу процессов - PID попадает в сообщение,
    // слот 15 (S_GET_PID) и в ps
    let (pid, r) = unsafe { run_pid(&name, &bytes, run_args) };
    if pid == 0 {
        kputs_utf8("таблица процессов полна (ps - список)\n");
        return;
    }
    match r {
        user::LaunchResult::Exited(code) => {
            kputs_utf8("PID ");
            kputdec(pid as usize);
            kputs_utf8(": программа завершена, код ");
            kputdec(code as usize);
            kputs_utf8(", ядро живо\n");
        }
        user::LaunchResult::Faulted(v, err, rip) => print_fault(v, err, rip),
        user::LaunchResult::Killed(slot, addr) => {
            kputs_utf8("программа убита ядром (слот ");
            kputdec(slot as usize);
            kputs(", адрес ");
            kputhex(addr as usize);
            kputs_utf8("), ядро живо\n");
        }
        user::LaunchResult::NotLoaded(w) => {
            kputs_utf8("не запущена: ");
            kputs(w);
            kputs("\n");
        }
    }
}

/// run A B (18б): две программы, каждая в СВОЁМ адресном пространстве
/// (личные CR3 и 2MiB-фрейм), чередование через yield (слот 16).
/// P1 стартует сразу, P2 - при первом переключении. Итоги - по PCB
/// обеих: launch_multi возвращает (pid1, pid2, последний результат).
/// Аргументы при двух программах не передаются (обе без аргументов).
fn cmd_run_two(name1: &[u8], name2: &[u8]) {
    let b1 = match unsafe { read_ofs_file(name1) } {
        Some(b) => b,
        None => {
            kputs_utf8("ошибка чтения первой программы\n");
            return;
        }
    };
    let b2 = match unsafe { read_ofs_file(name2) } {
        Some(b) => b,
        None => {
            kputs_utf8("ошибка чтения второй программы\n");
            return;
        }
    };
    kbd::set_rus(false);
    let n1 = name1.to_vec();
    let n2 = name2.to_vec();
    let (pid1, pid2, r) = unsafe { user::launch_multi(&n1, &b1, b"", &n2, &b2, b"") };
    match r {
        user::LaunchResult::NotLoaded(w) => {
            kputs_utf8("не запущено: ");
            kputs(w);
            kputs("\n");
            return;
        }
        _ => {}
    }
    for (pid, _nm) in [(pid1, name1), (pid2, name2)] {
        if pid == 0 {
            continue;
        }
        let sl = match procs::slot_by_pid(pid) {
            Some(sl) => sl,
            None => continue,
        };
        let mut nbuf = [0u8; 48];
        let nl = procs::name_at(sl, &mut nbuf);
        kputs("PID ");
        kputdec(pid as usize);
        kputc(b' ', ATTR_DEF);
        match core::str::from_utf8(&nbuf[..nl]) {
            Ok(s) => kputs_utf8(s),
            Err(_) => kputs_cp866(&nbuf[..nl]),
        }
        kputs_utf8(": ");
        match procs::state_at(sl) {
            procs::PState::Exited => {
                kputs_utf8("завершена, код ");
                kputdec(procs::exit_code_at(sl) as usize);
                kputs("\n");
            }
            procs::PState::Failed => {
                kputs_utf8("упала/убита (");
                kputdec(procs::exit_code_at(sl) as usize);
                kputs_utf8(")\n");
            }
            _ => kputs_utf8("не завершилась\n"),
        }
    }
}

/// edit <файл>: редактор на любом файле (без имени - привет.txt,
/// как в 17a); файла нет - пустой документ, сохранение создаст запись.
/// 17d: имя может быть в кавычках - имена с пробелами.
fn cmd_edit(arg: &[u8]) {
    let (name, title_cp): (Vec<u8>, Vec<u8>) = if arg.is_empty() {
        (
            NAME_PRIVET.as_bytes().to_vec(),
            NAME_PRIVET.as_bytes().to_vec(),
        )
    } else {
        let narg = match ofs::split_arg(arg) {
            Ok((n, _)) => n,
            Err(e) => {
                kputs_utf8(e);
                kputs("\n");
                return;
            }
        };
        match ofs::arg_to_name(narg) {
            Some(n) => (n, narg.to_vec()),
            None => {
                kputs_utf8("имя пустое или длиннее 47 байт\n");
                return;
            }
        }
    };
    if let Some(i) = ofs::ofs_find(&name) {
        if ofs::entry_size(i) as usize > editor::ED_CAP {
            kputs_utf8("файл больше 16384 байт - редактор не откроет (type - посмотреть)\n");
            return;
        }
    }
    let mut title = title_cp.clone();
    if ofs::ofs_find(&name).is_none() {
        let mut suf = [0u8; 16];
        let sn = ofs::utf8_to_cp866(" (новый)".as_bytes(), &mut suf);
        title.extend_from_slice(&suf[..sn]);
    }
    let (changed, saves) = run_editor(&name, &title);
    kputs_utf8("редактор закрыт: сохранений ");
    kputdec(saves);
    if changed {
        kputs_utf8(", были несохранённые правки");
    }
    kputs("\n");
}

/// type <файл>: содержимое на экран (CP866 как есть, \r скрыт),
/// большие файлы - первые 16384 байт. 17d: кавычки для имён с пробелами.
fn cmd_type(arg: &[u8]) {
    if arg.is_empty() {
        kputs_utf8("использование: type <файл> (ls - список)\n");
        return;
    }
    let narg = match ofs::split_arg(arg) {
        Ok((n, _)) => n,
        Err(e) => {
            kputs_utf8(e);
            kputs("\n");
            return;
        }
    };
    let name = match ofs::arg_to_name(narg) {
        Some(n) => n,
        None => {
            kputs_utf8("имя пустое или длиннее 47 байт\n");
            return;
        }
    };
    let i = match ofs::ofs_find(&name) {
        Some(i) => i,
        None => {
            kputs_utf8("файл не найден: ");
            kputs_cp866(arg);
            kputs("\n");
            return;
        }
    };
    let size = ofs::entry_size(i) as usize;
    let show = if size > editor::ED_CAP { editor::ED_CAP } else { size };
    let mut buf: Vec<u8> = Vec::new();
    buf.resize(((show + 511) / 512) * 512, 0);
    if !unsafe { ofs::ofs_read_file(ofs::entry_start(i), show as u32, buf.as_mut_ptr(), buf.len()) } {
        kputs_utf8("ошибка чтения с диска\n");
        return;
    }
    // 17d.2: экран - CP866, но файлы из Windows приходят в UTF-8
    // (Notepad по умолчанию) или CP1251 (ANSI). Валидный UTF-8
    // перекодируем utf8_to_cp866; CP1251 - по эвристике
    // looks_cp1251 формулой cp1251_to_cp866_byte; настоящий CP866
    // (привет.txt) печатаем байт в байт как раньше.
    let raw = &buf[..show];
    let mut disp: Vec<u8> = Vec::new();
    disp.resize(raw.len(), 0);
    let mut dlen = raw.len();
    if ofs::utf8_check(raw) {
        dlen = ofs::utf8_to_cp866(raw, &mut disp);
    } else if ofs::looks_cp1251(raw) {
        for k in 0..raw.len() {
            disp[k] = ofs::cp1251_to_cp866_byte(raw[k]);
        }
    } else {
        for k in 0..raw.len() {
            disp[k] = raw[k];
        }
    }
    for &b in &disp[..dlen] {
        match b {
            b'\r' => {}
            b => kputc(b, ATTR_DEF),
        }
    }
    if show < size {
        kputs_utf8("\n(показаны первые ");
        kputdec(show);
        kputs_utf8(" из ");
        kputdec(size);
        kputs_utf8(" байт)\n");
    } else if size > 0 && buf[show - 1] != b'\n' {
        kputc(b'\n', ATTR_DEF);
    }
}

/// del <файл>: удаление записи и освобождение блоков (16d).
/// 17d: кавычки для имён с пробелами.
fn cmd_del(arg: &[u8]) {
    if arg.is_empty() {
        kputs_utf8("использование: del <файл> (ls - список)\n");
        return;
    }
    let narg = match ofs::split_arg(arg) {
        Ok((n, _)) => n,
        Err(e) => {
            kputs_utf8(e);
            kputs("\n");
            return;
        }
    };
    let name = match ofs::arg_to_name(narg) {
        Some(n) => n,
        None => {
            kputs_utf8("имя пустое или длиннее 47 байт\n");
            return;
        }
    };
    if name == NAME_RING3.as_bytes() {
        kputs_utf8("внимание: boot-тесты 16b/17a ожидают ring3.bin\n");
    }
    let used0 = ofs::bitmap_used();
    if unsafe { ofs::ofs_delete(&name) } {
        kputs_utf8("удалено: ");
        kputs_cp866(arg);
        kputs_utf8(", освобождено ");
        kputdec((used0 - ofs::bitmap_used()) as usize);
        kputs_utf8(" блок(ов)\n");
    } else {
        kputs_utf8("файл не найден: ");
        kputs_cp866(arg);
        kputs("\n");
    }
}

fn cmd_kucha() {
    kputs_utf8("куча: ");
    kputdec(allocator::heap_allocations());
    kputs(" alloc, svobodno ");
    kputdec(allocator::heap_free());
    kputs(" bayt\n");
    let mut count = 0usize;
    for i in 0..ofs::TABLE_ENTRIES {
        if ofs::entry_flags(i) == ofs::FLAG_FILE {
            count += 1;
        }
    }
    let free = ofs::super_total_blocks() - ofs::bitmap_used();
    kputs_utf8("ОФС: файлов ");
    kputdec(count);
    kputs_utf8(", свободно ");
    kputdec(free as usize);
    kputs_utf8(" из ");
    kputdec(ofs::super_total_blocks() as usize);
    kputs_utf8(" блоков\n");
}

/// ps: таблица процессов (18a). Каждая запись - строка: PID, имя
/// файла (UTF-8 как в ОФС), состояние. Exited - история до
/// переиспользования слота, Failed - упала/убита. В 18a живой
/// процесс максимум один, поэтому к моменту ps Run-записей обычно
/// нет - таблица работает как журнал запусков.
fn cmd_ps() {
    let mut shown = 0usize;
    for i in 0..procs::MAX_PROC {
        let st = procs::state_at(i);
        if st == procs::PState::Free {
            continue;
        }
        shown += 1;
        kputs("PID ");
        kputdec(procs::pid_at(i) as usize);
        kputc(b' ', ATTR_DEF);
        let mut nm = [0u8; 48];
        let n = procs::name_at(i, &mut nm);
        // имя в PCB - UTF-8 (как в таблице ОФС); на случай мусора -
        // фолбэк на CP866-печать
        match core::str::from_utf8(&nm[..n]) {
            Ok(s) => kputs_utf8(s),
            Err(_) => kputs_cp866(&nm[..n]),
        }
        kputs_utf8(" - ");
        match st {
            procs::PState::Run => kputs_utf8("работает\n"),
            procs::PState::Ready => kputs_utf8("готов, ждёт CPU\n"),
            procs::PState::Exited => {
                kputs_utf8("завершилась, код ");
                kputdec(procs::exit_code_at(i) as usize);
                kputs("\n");
            }
            procs::PState::Failed => {
                kputs_utf8("упала/убита (");
                kputdec(procs::exit_code_at(i) as usize);
                kputs_utf8(")\n");
            }
            procs::PState::Free => {}
        }
    }
    if shown == 0 {
        kputs_utf8("процессов нет\n");
    }
    kputs_utf8("в таблице ");
    kputdec(shown);
    kputs_utf8(" из 8 слотов\n");
}

fn cmd_ver() {
    kputs_utf8("OSIRIS 64-bit, этап 18в: вытесняющая многозадачность (PIT/IRQ0)\n");
    kputs_utf8("куча 15c, ATA-PIO 16a, ОФС 16b-16d, ring 3 + ABI v6 17a, yield 18б, IRQ0 18в\n");
}

/// Исполнение одной команды (cmd в нижнем регистре, до 8 байт).
fn exec(line: &[u8]) {
    let (cmd, arg) = ofs::split_cmd(line);
    let n = if cmd.len() < 8 { cmd.len() } else { 8 };
    let mut lc = [0u8; 8];
    for i in 0..n {
        lc[i] = cmd[i].to_ascii_lowercase();
    }
    match &lc[..n] {
        b"" => {} // пустая строка - новый промпт
        b"help" | b"?" => cmd_help(),
        b"ls" => cmd_ls(),
        b"run" => cmd_run(arg),
        b"edit" => cmd_edit(arg),
        b"type" | b"cat" => cmd_type(arg),
        b"del" | b"rm" => cmd_del(arg),
        b"kucha" | b"free" => cmd_kucha(),
        b"ps" | b"procs" => cmd_ps(),
        b"cls" | b"clear" => kclear(),
        b"ver" => cmd_ver(),
        _ => kputs_utf8("нет такой команды (help - список)\n"),
    }
}

/// Оболочка вместо финального hlt: промпт возвращается после каждой
/// команды - в том числе после запусков ring 3 и редактора.
fn shell() -> ! {
    kputs_utf8("18в: Оболочка готова (help - команды, ps - процессы)\n");
    kputs_c(" ", ATTR_OK);
    let mut line = [0u8; LINE_CAP];
    loop {
        clr_eol(); // 17c: промпт всегда на чистой строке экрана
        kputs_c("osiris>", ATTR_OK);
        let n = read_line(&mut line);
        kputc(b'\n', ATTR_DEF);
        exec(&line[..n]);
    }
}

// ---------- точка входа ----------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // куча - ДО любых Box/Vec/String
    allocator::init_heap();

    kclear();
    kputs("OSIRIS 18b: yield i dva processa (CR3)\n");

    // --- 17c-фикс: init_protection ДО set_screen_api! Stage2 входит с
    // CR4.OSFXSR=0, и ПЕРВАЯ SSE-инструкция (Box::new в set_screen_api
    // копирует структуру movups'ами) даёт #UD -> triple fault ещё до
    // t1. Порядок "экран ДО защиты" больше не нужен: дамп падения
    // ядра печатается через слоты, которые к моменту юзер-фолтов
    // уже установлены, а init_protection (CR4+GDT/TSS/IDT) обязан
    // идти как можно раньше. ---
    let okprot = user::init_protection();
    let oktables = user::tables_sane();

    // экран для слотов ABI (SSE уже легален: OSFXSR включён выше)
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

    // --- 18в t1: таймер (remap PIC, PIT 100 Гц, sti). С этого места
    // IF=1 навсегда: тики приходят и в ядро (обработчик - только EOI
    // + счётчик), процессы в ring 3 вытесняются по кванту ---
    let oktimer = user::init_timer();
    kputs_c("[18v] t1: ", if oktimer { ATTR_OK } else { ATTR_ERR });
    kputs_c(
        if oktimer {
            "PIT 100 Gc + IRQ0: remap, maska, sti - tik prishel OK\n"
        } else {
            "PIT+IRQ0 FAIL\n"
        },
        if oktimer { ATTR_OK } else { ATTR_ERR },
    );

    // --- 17a t1: GDT/TSS/IDT - ДО всех тестов: любое падение ядра
    // теперь дамп, а не перезагрузка ---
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

    // --- 18a: таблица процессов (записи оставили тесты 17a;
    //     новый ring 3 не запускаем - чистые проверки данных) ---
    let ok18a = tests_18a();
    kputs_c(
        if ok18a { "18a: protsessy 3/3 OK (tablica, pid, perepolnenie)\n" } else { "18a: FAIL - sm. stroki vyshe\n" },
        if ok18a { ATTR_OK } else { ATTR_ERR },
    );

    // --- 18б: две программы с личными CR3 и yield (нужен dvoe.bin
    //     в ОФС; нет - пропускается) ---
    let ok18b = tests_18b();
    kputs_c(
        if ok18b { "18b: mnohozadachnost 3/3 OK (yield, cr3, izolyaciya)\n" } else { "18b: FAIL - sm. stroki vyshe\n" },
        if ok18b { ATTR_OK } else { ATTR_ERR },
    );

    // --- 18в: вытесняющая многозадачность (нужен spin.bin в ОФС;
    //     нет - пропускается) ---
    let ok18v = tests_18v();
    kputs_c(
        if ok18v { "18v: vytesnenie 3/3 OK (pit, irq0, kvant)\n" } else { "18v: FAIL - sm. stroki vyshe\n" },
        if ok18v { ATTR_OK } else { ATTR_ERR },
    );

    // --- 17b: оболочка вместо финального экрана (hlt): редактор
    //     доступен командой edit, промпт живёт после любого числа
    //     запусков ring 3 ---
    shell();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let vga = 0xb8000 as *mut u8;
    let error_msg = b"KERNEL PANIC!";
    for (i, &byte) in error_msg.iter().enumerate() {
        unsafe {
            *vga.offset(i as isize * 2) = byte;
            *vga.offset(i as isize * 2 + 1) = 0x4F;
        }
    }
    // 17b: детали паники в строку 2 - место (файл:строка) без
    // аллокаций (Display у PanicInfo аллоцирует - в панике нельзя).
    // Кейс 17b: выход за границу таблицы в kbd.rs лечился вслепую,
    // пока место паники не видно; с этой строкой причина видна сразу.
    kgoto(0, 2);
    kputs("panic at ");
    match info.location() {
        Some(loc) => {
            kputs(loc.file());
            kputs(":");
            kputdec(loc.line() as usize);
        }
        None => kputs("?"),
    }
    kputs("\n");
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) }
    }
}
