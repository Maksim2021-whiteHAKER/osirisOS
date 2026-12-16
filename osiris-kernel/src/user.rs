// osiris-kernel/src/user.rs
// ============================================================
// user.rs - ring 3 + ABI v6, этап 18в.
// Первая настоящая защита ядра: пользовательские программы
// исполняются в КОЛЬЦЕ 3 и общаются с ядром через гейт INT 0x30.
// 18в: ВЫТЕСНЯЮЩАЯ многозадачность - таймер PIT (IRQ0, remap PIC
// на 0x20) тикает 100 Гц; из ring 3 тик ВЫТЕСНЯЕТ процесс
// (round-robin, тот же механизм переключения, что у yield),
// из ring 0 - только EOI + счётчик тиков (никаких гонок на
// PCB/экране: обработчик в ядре ничего не трогает).
//
// Почему так (в наследство от старой линии этапов 12-14):
//   - там программа работала в ring 0 на СТЕКЕ ЯДРА и могла
//     перезаписать ядро; здесь тот же интерфейс, но честный
//   - ABI v3 = слоты 0..12 этапа 14 байт-в-байт (osapi.h),
//     13 = выход (новое: long mode, вызов через int 0x30)
//
// Архитектура:
//   GDT (своя, в .bss ядра):
//     0x08 код ядра, 0x10 данные ядра (после lgdt сегменты
//     перезагружаются - семантики как у stage2),
//     0x18 данные user (DPL3), 0x20 код user (DPL3), 0x28 TSS64
//   TSS64: rsp0 = 0x80000 (стек syscall/fault), ist1 = 0x7B000
//     (стек double fault - у #DF свой стек, чтобы ядро дожило)
//   IDT (своя, 256 векторов): 0..31 - исключения, 0x30 - гейт
//     DPL3 (syscall), остальные - generic; у #DF (8) - IST1
//   Страницы (stage2, 17a): PD[1] (0x200000-0x400000) - U/S,
//     всё остальное supervisor-only: запись юзера в ядро = PF
//
// Память ring 3:
//   0x200000 - загрузка программы (предел 1 МиБ, дальше -
//     пользовательский стек 0x3F0000)
//   указатели ABI валидируются: [0x200000, 0x400000) - иначе
//     программа убита (адрес печатается)
//
// Контракт запуска (аналог этапа 14):
//   вход: RBX = версия ABI (3), DS/ES/FS/GS = 0x1B,
//         SS:RSP = 0x1B:0x3F0000, RFLAGS.IF = 0 (прерываний нет)
//   вызов: INT 0x30, RAX = слот, RBX/RCX/RDX = аргументы,
//          результат в RAX; ВСЕ регистры сохраняются (кроме RAX)
//   выход: слот 13 (код в RBX) или исключение (программа упала)
//
// Возврат в ядро: return_to_kernel восстанавливает сохранённый
// launch()'ем rsp ядра - стек syscall (rsp0) бросается как есть,
// следующее прерывание начинается с чистого верха.
//
// Экранные слоты идут через ScreenApi (fn-указатели, ставит
// main.rs) - модуль не зависит от VGA и тестируется на host'е.
// Слоты ОФС идут через crate::ata/crate::ofs (в host-тесте -
// фейковый контроллер с настоящим образом, как в 16b/16d).
// ============================================================

use crate::kbd;
use crate::ofs;
use crate::procs;
use alloc::format;
use alloc::vec::Vec;

// ---------- константы памяти и селекторов ----------

pub const SEL_KCODE: u16 = 0x08;
// селекторы используются в asm литералами (load_gdt_asm, isr_common,
// enter_user); константы - справочник контракта
#[allow(dead_code)]
pub const SEL_KDATA: u16 = 0x10;
#[allow(dead_code)]
pub const SEL_UDATA: u16 = 0x18;
#[allow(dead_code)]
pub const SEL_UCODE: u16 = 0x20;
pub const SEL_TSS: u16 = 0x28;

/// Загрузка программы (18б: личные страницы процесса, PT[256..511]
/// таблицы процесса - VMA 0x300000-0x400000, U/S; образ ядра
/// 0x200000-0x21E000 в тех же таблицах supervisor - ring 3 не видит).
pub const PROG_ADDR: u64 = 0x30_0000;
/// Предел размера программы (стек юзера выше 0x3F0000... ниже -
/// программа растёт вверх от 0x300000, стек вниз от 0x3F0000).
pub const PROG_MAX: u64 = 0x10_0000;
/// Верх пользовательского стека.
pub const USER_STACK_TOP: u64 = 0x3F_0000;
/// Диапазон валидных указателей ring 3 (пользовательская зона PT).
pub const USER_LO: u64 = 0x30_0000;
pub const USER_HI: u64 = 0x40_0000;

/// Стек syscall/fault (rsp0 в TSS) - в supervisor-странице 0:
/// над кучей (0x50000..0x60000), под стеком ядра 0x90000.
pub const RSP0_TOP: u64 = 0x8_0000;
/// Стек double fault (IST1).
pub const IST1_TOP: u64 = 0x7_B000;

/// Куча начинается в 0x50000 (allocator.rs) - всё, что ядро
/// кладёт в .bss ниже ядра, обязано кончиться до неё.
pub const HEAP_ADDR: u64 = 0x5_0000;

pub const ABI_VERSION: u64 = 6;

// ---------- слоты ABI v6 (v5 + yield, 18б) ----------

pub const S_PRINT_STRING: u64 = 0; // (RBX=ptr CP866)
pub const S_PRINT_UTF8: u64 = 1; // (RBX=ptr UTF-8)
pub const S_PRINT_UINT: u64 = 2; // (RBX=n)
pub const S_PRINT_INT: u64 = 3; // (RBX=n)
pub const S_PRINT_HEX: u64 = 4; // (RBX=n)
pub const S_OFS_READ: u64 = 5; // (RBX=name, RCX=buf, RDX=max) -> size/-1/-2/-3
pub const S_OFS_WRITE: u64 = 6; // (RBX=name, RCX=text) -> size/-1
pub const S_OFS_DELETE: u64 = 7; // (RBX=name) -> size/-1
pub const S_OFS_FREE: u64 = 8; // () -> свободных блоков
pub const S_UPTIME: u64 = 9; // () -> тики PIT (~10 мс/тик, 18в)
pub const S_READ_KEY: u64 = 10; // () -> контракт kbd_read_key
pub const S_SET_CURSOR: u64 = 11; // (RBX=pos 0..1999) - но не выше стартовой позиции программы
pub const S_CLEAR: u64 = 12; // ()
pub const S_EXIT: u64 = 13; // (RBX=код) - управление программе не вернётся
pub const S_GET_ARGS: u64 = 14; // (RBX=buf, RCX=max) -> сколько байт скопировано / -1
pub const S_GET_PID: u64 = 15; // () -> PID процесса (18a); 0 = процесса нет
pub const S_YIELD: u64 = 16; // () -> 0; уступить CPU следующему Ready (18б)

/// Вектор syscall-гейта.
pub const VEC_SYSCALL: u64 = 0x30;

/// Вектор таймера (IRQ0 после remap PIC: master -> 0x20..0x27).
pub const VEC_TIMER: u64 = 32;
/// Частота PIT (Гц): квант планировщика ~10 мс.
pub const PIT_HZ: u32 = 100;

/// Пределы строк ABI:
pub const CAP_PRINT: u64 = 256; // print_*: длиннее - обрезка
pub const CAP_NAME: u64 = 48; // имя ОФС: нет \0 в 48 байтах -> файл не найдётся
pub const CAP_TEXT: u64 = 4096; // ofs_write: длиннее - обрезка
pub const CAP_OFS_BUF: u64 = 4096; // ofs_read: файл больше -> -3
pub const CAP_ARGS: usize = 128; // строка аргументов программы (17d)

// ---------- результат запуска программы ----------

/// Чем закончилась программа (launch -> main).
#[derive(Clone, Copy, PartialEq)]
pub enum LaunchResult {
    /// Нормальный выход (слот 13): код выхода.
    Exited(u64),
    /// Падение: вектор исключения, код ошибки CPU, RIP.
    Faulted(u64, u64, u64),
    /// Убита ядром (плохой указатель в слоте): слот и адрес.
    Killed(u64, u64),
    /// Файл пуст или больше PROG_MAX.
    NotLoaded(&'static str),
}

// статические результаты: kernel - читает collect_result,
// host - уходят в панику из leave_task
static mut R_EXITED: bool = false;
static mut R_KILLED: bool = false;
static mut R_CODE: u64 = 0;
static mut R_VECTOR: u64 = 0;
static mut R_ERR: u64 = 0;
static mut R_RIP: u64 = 0;
static mut R_SLOT: u64 = 0;
static mut R_ADDR: u64 = 0;

// ---------- фрейм прерывания (порядок полей = порядок push) ----------

// isr_common: CPU-фрейм [rip cs rfl rsp ss] (+err у части исключений)
// -> stub: errcode (0, если CPU не пушил) + vector -> 15 push GPR.
// Память (низ -> верх): r15..rax, vector, err, rip, cs, rflags, rsp, ss.
#[repr(C)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub err: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

// ---------- GDT / TSS / IDT ----------

const GDT_KERNEL_CODE: u64 = 0x00AF_9A00_0000_FFFF;
const GDT_KERNEL_DATA: u64 = 0x00CF_9200_0000_FFFF;
const GDT_USER_DATA: u64 = 0x00CF_F200_0000_FFFF;
const GDT_USER_CODE: u64 = 0x00AF_FA00_0000_FFFF;

/// GDT: null, kcode, kdata, udata, ucode, TSS (16 байт = 2 слота).
pub const GDT_LEN: usize = 7; // слотов по 8 байт
pub const GDT_BYTES: usize = GDT_LEN * 8; // 56, лимит = 55

pub static mut GDT: [u64; GDT_LEN] = [0; GDT_LEN];

/// 64-битный TSS (104 байта, лимит дескриптора 0x67).
/// 17c-фикс: по спеке Intel RSP0 лежит на СМЕЩЕНИИ 4 (после u32
/// reserved), а repr(C, align(8)) вставлял паддинг - CPU читал
/// rsp0 с offset 4 как неканоничный мусор -> #SS(0) на каждом
/// int 0x30 из кольца 3 (поймано в QEMU: unpacked = #SS,
/// packed(4) = 430+ сискаллов). packed(4) даёт раскладку спеки:
/// r1@0, rsp0@4, rsp1@12, rsp2@20, r2@28, ist1@32...
#[repr(C, packed(4))]
pub struct Tss64 {
    pub r1: u32,
    pub rsp0: u64,
    pub rsp1: u64,
    pub rsp2: u64,
    pub r2: u64,
    pub ist1: u64,
    pub ist2: u64,
    pub ist3: u64,
    pub ist4: u64,
    pub ist5: u64,
    pub ist6: u64,
    pub ist7: u64,
    pub r3: u64,
    pub iopb: u16,
}

pub static mut TSS: Tss64 = Tss64 {
    r1: 0,
    rsp0: 0,
    rsp1: 0,
    rsp2: 0,
    r2: 0,
    ist1: 0,
    ist2: 0,
    ist3: 0,
    ist4: 0,
    ist5: 0,
    ist6: 0,
    ist7: 0,
    r3: 0,
    iopb: 0,
};

/// IDT-вход: 16 байт.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct IdtEntry {
    pub off_lo: u16,
    pub sel: u16,
    pub ist: u8,
    pub flags: u8,
    pub off_mid: u16,
    pub off_hi: u32,
    pub zero: u32,
}

pub const IDT_LEN: usize = 256;
pub static mut IDT: [IdtEntry; IDT_LEN] = [IdtEntry {
    off_lo: 0,
    sel: 0,
    ist: 0,
    flags: 0,
    off_mid: 0,
    off_hi: 0,
    zero: 0,
}; IDT_LEN];

// дескрипторы lgdt/lidt: лимит u16 + база u64. #[no_mangle]: на эти
// имена ссылается asm (rip+GDT_DESC).
#[no_mangle]
pub static mut GDT_DESC: [u8; 10] = [0; 10];
#[no_mangle]
pub static mut IDT_DESC: [u8; 10] = [0; 10];

// ---------- 18б: таблицы страниц ядра и процессов ----------

// 18б, ИСПРАВЛЕНИЕ: НЕ релоцируем ядро. Ядро собрано не-PIC - LLVM
// ставит АБСОЛЮТНЫЕ ссылки на статики/.rodata (mov rdi, imm32 по
// адресам линковки 0x20xxxx); копия образа на 0x100000 рассыпается
// (проверено на железе: копия стартовала, диагностика A/B горела,
// ядро висело до первой печати - статик в старом мусорном .bss).
// Изоляция ring 3 - ПАЙДЖИНГОМ ПРОЦЕССОВ (build_proc_table): PD[1]
// разбивается на 4K-страницы - VMA 0x200000-0x21E000 (образ ядра:
// код+data+bss) отображается supervisor-identity в КАЖДОЙ таблице
// (ring 3 не может ни читать, ни писать), а пользовательская зона
// 0x300000-0x400000 (PT[256..511], 1 МиБ) - личные страницы процесса
// (U/S) на физический 2MiB-фрейм. Программа линкуется на 0x300000
// ([org 0x300000]), стек юзера 0x3F0000. ЯДРО исполняется в ЛЮБОЙ
// таблице (identity-часть везде) - переключение CR3 только при
// переключении процессов (yield/exit), не на входе syscall.
#[no_mangle]
pub static mut K_CR3: u64 = 0; // таблицы stage2 - leave_task возвращает его
static mut K_PML4: u64 = 0;
static mut K_PDPT: u64 = 0;
static mut K_PD: u64 = 0;

/// Пул страниц таблиц процессов: 4 страницы (PML4+PDPT+PD+PT = 16 КиБ)
/// на процесс, 8 процессов = 128 КиБ (0x16000..0x36000). Зона свободна:
/// таблицы stage2 кончились на 0x14FFF, heap начинается с 0x50000.
const PROC_TAB_POOL: u64 = 0x1_6000;
const PROC_TAB_POOL_END: u64 = 0x4_0000;
static mut PROC_TAB_NEXT: u64 = PROC_TAB_POOL;

/// Пользовательские 2MiB-фреймы: с 0x400000 по 0x200000 на процесс
/// (VMA 0x300000 -> страницы фрейма; стек юзера 0x3F0000 - внутри).
/// 8 фреймов до 0x2000000 - в пределах 30 МБ RAM. После завершения
/// запуска фрейм и таблицы возвращаются в стеки свободных.
const USER_FRAME_BASE: u64 = 0x40_0000;
const USER_FRAME_END: u64 = 0x200_0000;
static mut USER_FRAME_NEXT: u64 = USER_FRAME_BASE;
static mut FRAME_FREE: [u64; 8] = [0; 8];
static mut FRAME_FREE_N: usize = 0;
static mut TAB_FREE: [u64; 8] = [0; 8];
static mut TAB_FREE_N: usize = 0;

/// Граница образа ядра: 0x21D0F0 (конец .bss), округляем вверх до
/// 4K-страницы -> PT[0..30) supervisor (0x200000..0x21E000).
const KERN_PAGES: u64 = 30;
/// Первый 4K-индекс пользовательской зоны в PT (VMA 0x300000).
const USER_PT_FIRST: u64 = 256; // (0x300000-0x200000)/0x1000

// ---------- чистые сборщики таблиц (тестируются на host'е) ----------

/// Заполняет GDT константными дескрипторами (TSS - нулями,
/// база проставляется set_tss_desc).
pub fn fill_gdt() {
    unsafe {
        GDT[0] = 0;
        GDT[1] = GDT_KERNEL_CODE;
        GDT[2] = GDT_KERNEL_DATA;
        GDT[3] = GDT_USER_DATA;
        GDT[4] = GDT_USER_CODE;
        GDT[5] = 0;
        GDT[6] = 0;
    }
}

/// 16-байтовый дескриптор 64-битного TSS для базы base
/// (лимит 103, P=1, тип = available 64-bit TSS).
pub fn tss_desc_bytes(base: u64) -> [u64; 2] {
    let limit: u64 = 103;
    let lo = (limit & 0xFFFF)
        | ((base & 0xFFFF) << 16)
        | (((base >> 16) & 0xFF) << 32)
        | (0x89u64 << 40)
        | (((base >> 24) & 0xFF) << 56);
    [lo, base >> 32]
}

/// Проставляет в GDT дескриптор TSS на базу &TSS.
pub fn set_tss_desc() {
    unsafe {
        let base = core::ptr::addr_of!(TSS) as u64;
        let d = tss_desc_bytes(base);
        GDT[5] = d[0];
        GDT[6] = d[1];
    }
}

fn set_desc_bytes(buf: &mut [u8; 10], base: u64, limit: u16) {
    let lim = limit.to_le_bytes();
    let b = base.to_le_bytes();
    buf[0] = lim[0];
    buf[1] = lim[1];
    for i in 0..8 {
        buf[2 + i] = b[i];
    }
}

/// Заполняет IDT по таблице хендлеров:
/// table[0..31] - исключения, table[32] - таймер IRQ0 (18в),
/// table[33] - generic, table[34] - syscall.
/// У вектора 8 (DF) - IST1, у 0x30 - DPL3.
pub fn fill_idt(table: &[usize; 35]) {
    unsafe {
        for i in 0..IDT_LEN {
            let (handler, flags, ist) = if (i as u64) == VEC_SYSCALL {
                (table[34], 0xEEu8, 0u8) // P=1, DPL=3, interrupt gate
            } else if (i as u64) == VEC_TIMER {
                (table[32], 0x8Eu8, 0) // P=1, DPL=0 (только ring 0)
            } else if i < 32 {
                (table[i], 0x8Eu8, if i == 8 { 1 } else { 0 })
            } else {
                (table[33], 0x8Eu8, 0)
            };
            IDT[i] = encode_idt(handler as u64, SEL_KCODE, flags, ist);
        }
    }
}

/// Кодирование одного IDT-входа (для тестов и fill_idt).
pub fn encode_idt(handler: u64, sel: u16, flags: u8, ist: u8) -> IdtEntry {
    IdtEntry {
        off_lo: (handler & 0xFFFF) as u16,
        sel,
        ist: ist & 0x07,
        flags,
        off_mid: ((handler >> 16) & 0xFFFF) as u16,
        off_hi: ((handler >> 32) & 0xFFFF_FFFF) as u32,
        zero: 0,
    }
}

/// Чистая проверка собранных таблиц ДО lgdt (host тоже):
/// GDT-дескрипторы, TSS-дескриптор, IDT-входы; адреса в безопасной
/// зоне (< HEAP_ADDR - вне кучи, VGA и BIOS-зон) - только в ядре,
/// на host'е (PIE) таблицы лежат где угодно и проверка не валидна.
pub fn tables_sane() -> bool {
    unsafe {
        let gdt_ok = GDT[1] == GDT_KERNEL_CODE
            && GDT[2] == GDT_KERNEL_DATA
            && GDT[3] == GDT_USER_DATA
            && GDT[4] == GDT_USER_CODE;
        let base = core::ptr::addr_of!(TSS) as u64;
        let d = tss_desc_bytes(base);
        let tss_ok = GDT[5] == d[0] && GDT[6] == d[1] && TSS.rsp0 == RSP0_TOP && TSS.ist1 == IST1_TOP;
        let idt_ok = IDT[48].flags == 0xEE
            && IDT[48].sel == SEL_KCODE
            && IDT[48].ist == 0
            && IDT[32].flags == 0x8E // 18в: таймер IRQ0
            && IDT[32].ist == 0
            && IDT[8].ist == 1
            && IDT[8].flags == 0x8E
            && IDT[0].flags == 0x8E
            && IDT[13].flags == 0x8E
            && IDT[14].flags == 0x8E
            && IDT[32].flags == 0x8E
            && IDT[33].flags == 0x8E;
        // адреса статиков осмысленны только в ядре (свой линкер-скрипт)
        #[cfg(not(target_os = "linux"))]
        let addr_ok = base + 104 <= HEAP_ADDR
            && (core::ptr::addr_of!(IDT) as u64) + 4096 <= HEAP_ADDR
            && (core::ptr::addr_of!(GDT) as u64) + GDT_BYTES as u64 <= HEAP_ADDR;
        #[cfg(target_os = "linux")]
        let addr_ok = true;
        gdt_ok && tss_ok && idt_ok && addr_ok
    }
}

// ---------- имена исключений (для сообщений) ----------

pub fn fault_name(v: u64) -> &'static str {
    match v {
        0 => "DE (delenie na nol)",
        2 => "NMI",
        3 => "BP (breakpoint)",
        4 => "OF (perpolnenie)",
        5 => "BR (bound)",
        6 => "UD (nedopustimaya instrukciya)",
        7 => "NM (soprocessor)",
        8 => "DF (dvoynaya oshibka)",
        10 => "TS (nevalidnyy TSS)",
        11 => "NP (segmenta net)",
        12 => "SS (steckovyy segment)",
        13 => "GP (obschaya zashchita)",
        14 => "PF (stranitsa)",
        16 => "MF (FPU)",
        17 => "AC (alignment)",
        18 => "MC (mashina)",
        19 => "XM (SIMD)",
        _ => "neizvestnoe",
    }
}

// ---------- экран (fn-указатели от main.rs) ----------

pub struct ScreenApi {
    /// CP866-байты (\r пропускается, \n = новая строка)
    pub out_cp866: fn(&[u8]),
    /// UTF-8 байты -> CP866 (конвертация в main)
    pub out_utf8: fn(&[u8]),
    pub out_uint: fn(u64),
    pub out_int: fn(i64),
    pub out_hex: fn(u64),
    /// линейная позиция 0..1999
    pub set_cursor: fn(usize),
    pub clear: fn(),
    /// дамп падения ядра (ASCII, цвет ошибки)
    pub fault: fn(&str),
}

static mut SCR: Option<ScreenApi> = None;

/// Позиция экрана в момент запуска программы (устанавливает main.rs
/// перед user::launch). Слёт S_SET_CURSOR из ring 3 может ставить
/// курсор только НА ЭТУ позицию и ниже - иначе программа переносит
/// курсор оболочки в середину лога и весь следующий вывод печатает
/// поверх напечатанного (мусор + двойные строки).
pub static mut LAUNCH_BASE: usize = 0;

/// Установить стартовую границу слота set_cursor перед запуском.
pub fn set_launch_base(pos: usize) {
    unsafe {
        LAUNCH_BASE = pos;
    }
}

/// Аргументы программы из командной строки оболочки (17d):
/// `run prog.bin привет, мир` -> всё после имени файла. Ядро хранит
/// строку у себя (CP866, до CAP_ARGS), программа читает её слотом
/// S_GET_ARGS в свой буфер - как ofs_read, без новых страниц юзера.
/// 18б: строка пишется и в PCB ТЕКУЩЕГО процесса - у каждого
/// процесса свои аргументы; глобальные ARGS остаются для
/// совместимости (host-тесты, процессы отсутствуют).
static mut ARGS: [u8; CAP_ARGS] = [0; CAP_ARGS];
static mut ARGS_LEN: usize = 0;

/// Задать аргументы следующего запуска (main.rs перед user::launch).
/// 18б: пишутся и в PCB текущего процесса (spawn уже поставил
/// CURRENT), и в глобальные ARGS - слот 14 читает из PCB.
pub fn set_launch_args(a: &[u8]) {
    unsafe {
        let n = a.len().min(CAP_ARGS);
        ARGS[..n].copy_from_slice(&a[..n]);
        ARGS_LEN = n;
        procs::set_args_current(&a[..n]);
    }
}

static NO_SCR: ScreenApi = ScreenApi {
    out_cp866: |_| {},
    out_utf8: |_| {},
    out_uint: |_| {},
    out_int: |_| {},
    out_hex: |_| {},
    set_cursor: |_| {},
    clear: || {},
    fault: |_| {},
};

/// main.rs ставит реальные функции до init_protection.
pub fn set_screen_api(s: ScreenApi) {
    unsafe {
        SCR = Some(s);
    }
}

fn scr() -> &'static ScreenApi {
    unsafe {
        match &*core::ptr::addr_of!(SCR) {
            Some(s) => s,
            None => &NO_SCR,
        }
    }
}

// ---------- валидация указателей ring 3 ----------

/// Указатель+len внутри пользовательской зоны.
/// addr проверяется СВЕРХУ тоже: иначе USER_HI - addr уходит в
/// переполнение (в release - молча) и большой адрес проходит.
pub fn user_range_ok(addr: u64, len: u64) -> bool {
    addr >= USER_LO && addr <= USER_HI && len <= USER_HI - addr
}

/// NUL-строка из памяти ring 3 (читает ЯДРО - supervisor может
/// читать user-страницы; в 64-битном режиме сегментных лимитов
/// нет, поэтому граница проверяется ТОЛЬКО диапазоном).
/// Нет \0 в cap байтах -> обрезка (для print_*).
pub unsafe fn user_cstr(addr: u64, cap: u64) -> Option<Vec<u8>> {
    if !user_range_ok(addr, 1) {
        return None;
    }
    let mut v = Vec::new();
    let mut p = addr;
    let end = addr + cap;
    while p < end {
        if !user_range_ok(p, 1) {
            return None;
        }
        let b = (p as *const u8).read_volatile();
        if b == 0 {
            return Some(v);
        }
        v.push(b);
        p += 1;
    }
    Some(v) // кап - обрезано без \0
}

// ---------- слоты ОФС (16b/16d поверх валидации) ----------

unsafe fn slot_ofs_read(name_p: u64, buf: u64, max: u64) -> i64 {
    let name = match user_cstr(name_p, CAP_NAME) {
        Some(n) if !n.is_empty() => n,
        _ => return -1,
    };
    if !user_range_ok(buf, 1) || max == 0 {
        return -3;
    }
    // файл целиком в kernel-буфер (предел CAP_OFS_BUF), потом в user
    static mut OFS_TMP: [u16; 2048] = [0; 2048]; // 4 КиБ
    let i = match ofs::ofs_find(&name) {
        Some(i) => i,
        None => return -1,
    };
    let size = ofs::entry_size(i);
    if size == 0 {
        return 0;
    }
    if (size as u64) > CAP_OFS_BUF || (size as u64) > max {
        return -3;
    }
    let ok = ofs::ofs_read_file(
        ofs::entry_start(i),
        size,
        core::ptr::addr_of_mut!(OFS_TMP) as *mut u8,
        4096,
    );
    if !ok {
        return -2;
    }
    let tmp = core::ptr::addr_of!(OFS_TMP) as *const u8;
    core::ptr::copy_nonoverlapping(tmp, buf as *mut u8, size as usize);
    size as i64
}

unsafe fn slot_ofs_write(name_p: u64, text_p: u64) -> i64 {
    let name = match user_cstr(name_p, CAP_NAME) {
        Some(n) if !n.is_empty() && n.len() <= 47 => n,
        _ => return -1,
    };
    let text = match user_cstr(text_p, CAP_TEXT) {
        Some(t) => t,
        None => return -1,
    };
    match ofs::ofs_save_file(&name, text.as_ptr(), text.len()) {
        Some(_) => text.len() as i64,
        None => -1,
    }
}

unsafe fn slot_ofs_delete(name_p: u64) -> i64 {
    let name = match user_cstr(name_p, CAP_NAME) {
        Some(n) if !n.is_empty() => n,
        _ => return -1,
    };
    let size = match ofs::ofs_find(&name) {
        Some(i) => ofs::entry_size(i) as i64,
        None => return -1,
    };
    if ofs::ofs_delete(&name) {
        size
    } else {
        -1
    }
}

/// Слот 14 (17d): скопировать строку аргументов программы в буфер
/// пользователя. RBX=buf, RCX=max -> сколько байт скопировано;
/// -1 = плохой буфер (вне памяти юзера) или max = 0. Аргументов нет -
/// вернётся 0. 18б: аргументы берутся из PCB ТЕКУЩЕГО процесса
/// (личная строка); если процесса нет (host-тесты) - глобальные ARGS.
/// Только буфер юзера - как в ofs_read. pub - host-тест 17d.
/// Валидация ВЕСЬ диапазона buf..buf+max (не только первого байта):
/// буфер у самой границы 0x3FFFFF не должен дать копирование за
/// USER_HI в область ядра.
pub unsafe fn slot_get_args(buf: u64, max: u64) -> i64 {
    if max == 0 || !user_range_ok(buf, max) {
        return -1;
    }
    // 18б: у каждого процесса своя строка в PCB
    if procs::current_slot().is_some() {
        return procs::args_copy_current(buf as *mut u8, max as usize) as i64;
    }
    let n = unsafe { ARGS_LEN };
    let n = (n as u64).min(max) as usize;
    let args = unsafe { core::ptr::addr_of!(ARGS).read() };
    core::ptr::copy_nonoverlapping(args.as_ptr(), buf as *mut u8, n);
    n as i64
}

// ---------- диспетчер слотов ----------

/// Обработка INT 0x30. Пишет результат во fr.rax; слоты с выходом
/// (13) и с ошибкой валидации не возвращают управление (leave_task).
unsafe fn abi_dispatch(fr: &mut Frame) {
    fr.rax = slot_result(fr);
}

unsafe fn slot_result(fr: &mut Frame) -> u64 {
    let a = fr.rbx; // аргумент 1
    let b = fr.rcx; // аргумент 2
    let c = fr.rdx; // аргумент 3
    match fr.rax {
        S_PRINT_STRING => match user_cstr(a, CAP_PRINT) {
            Some(s) => (scr().out_cp866)(&s),
            None => {
                kill(fr, S_PRINT_STRING, a);
            }
        },
        S_PRINT_UTF8 => match user_cstr(a, CAP_PRINT) {
            Some(s) => (scr().out_utf8)(&s),
            None => {
                kill(fr, S_PRINT_UTF8, a);
            }
        },
        S_PRINT_UINT => (scr().out_uint)(a),
        S_PRINT_INT => (scr().out_int)(a as i64),
        S_PRINT_HEX => (scr().out_hex)(a),
        S_OFS_READ => return slot_ofs_read(a, b, c) as u64,
        S_OFS_WRITE => return slot_ofs_write(a, b) as u64,
        S_OFS_DELETE => return slot_ofs_delete(a) as u64,
        S_OFS_FREE => return (ofs::super_total_blocks() - ofs::bitmap_used()) as u64,
        S_UPTIME => return timer_ticks(),
        S_READ_KEY => return kbd::kbd_read_key() as i64 as u64,
        S_SET_CURSOR => {
            let pos = if a > 1999 { 1999 } else { a as usize };
            // 17c: запрет переноса курсора выше стартовой позиции -
            // вывод программы продолжается от её же вывода
            if pos >= unsafe { core::ptr::addr_of!(LAUNCH_BASE).read() } {
                (scr().set_cursor)(pos);
            }
        }
        S_CLEAR => (scr().clear)(),
        S_GET_ARGS => return slot_get_args(a, b) as u64,
        S_GET_PID => return procs::current_pid() as u64,
        S_YIELD => {
            // 18б: уступить CPU. Если есть Ready-сосед - фрейм и CR3
            // переключаются на него (iretq уйдёт в ДРУГОЙ процесс);
            // если нет - холостой yield: продолжение текущего.
            sched_yield(fr);
            return 0;
        }
        S_EXIT => {
            // выход: текущему - Exited(code); живым соседям - CPU
            // по кругу; последний - leave_task (в ядро, CR3 ядра)
            task_exit(fr, true, a, 0, 0, 0, 0);
            // при переключении управление уже уходит соседу через iretq
        }
        _ => return (-1i64) as u64, // неизвестный слот
    }
    0
}

/// Плохой указатель/строка в слоте: программа убита. 18б: если есть
/// живые соседи - управление уходит им; иначе - в ядро.
unsafe fn kill(fr: &mut Frame, slot: u64, addr: u64) -> u64 {
    task_exit(fr, false, slot, slot, addr, fr.vector, fr.err);
    0
}

// ---------- 18б: планировщик (кооперативный) ----------

unsafe fn write_cr3(v: u64) {
    core::arch::asm!("mov cr3, {}", in(reg) v, options(nostack), options(preserves_flags));
}

/// Загрузить контекст слота в фрейм прерывания (22 qwords).
unsafe fn load_ctx_into(fr: &mut Frame, slot: usize) {
    let mut ctx = [0u64; procs::CTX_WORDS];
    procs::ctx_copy(slot, &mut ctx);
    core::ptr::copy_nonoverlapping(
        ctx.as_ptr(),
        fr as *mut Frame as *mut u64,
        procs::CTX_WORDS,
    );
}

/// Сохранить фрейм прерывания в PCB слота.
unsafe fn save_ctx_from(fr: &Frame, slot: usize) {
    let mut ctx = [0u64; procs::CTX_WORDS];
    core::ptr::copy_nonoverlapping(
        fr as *const Frame as *const u64,
        ctx.as_mut_ptr(),
        procs::CTX_WORDS,
    );
    procs::set_ctx(slot, &ctx);
}

/// Слот 16 (yield): сохранить контекст текущего, найти Ready и
/// переключиться (фрейм + CR3). Ready нет - холостой возврат.
unsafe fn sched_yield(fr: &mut Frame) {
    let cur = match procs::current_slot() {
        Some(i) => i,
        None => return, // yield вне процесса - холостой
    };
    save_ctx_from(fr, cur);
    match procs::pick_next(cur) {
        Some(nx) => {
            procs::switch_to(cur, nx); // cur Run->Ready, nx Ready->Run
            load_ctx_into(fr, nx);
            write_cr3(procs::cr3_at(nx));
            // rax = 0 поставит abi_dispatch (результат yield у обоих)
        }
        None => {
            // остаёмся: состояние Run не менялось, контекст уже в PCB -
            // перечитаем его же в фрейм (без изменений по сути)
            load_ctx_into(fr, cur);
        }
    }
}

/// Общий путь завершения процесса (exit слот 13, kill, падение):
/// finish в PCB, затем - живому соседу CPU (контекст + CR3), а если
/// соседей нет - leave_task (CR3 ядра восстановит leave_task-asm).
/// ok=true -> Exited(code); ok=false, kslot>0 -> Killed(slot, addr);
/// ok=false, kslot=0 -> Faulted(vector, err, rip).
unsafe fn task_exit(
    fr: &mut Frame,
    ok: bool,
    code: u64,
    kslot: u64,
    addr: u64,
    vector: u64,
    err: u64,
) {
    // статики результата: финальный выход уйдёт в collect_result
    if ok {
        R_EXITED = true;
        R_KILLED = false;
        R_CODE = code;
    } else if kslot != 0 {
        R_EXITED = false;
        R_KILLED = true;
        R_SLOT = kslot;
        R_ADDR = addr;
        R_VECTOR = vector;
        R_RIP = fr.rip;
    } else {
        R_EXITED = false;
        R_KILLED = false;
        R_VECTOR = vector;
        R_ERR = err;
        R_RIP = fr.rip;
    }
    // PCB: текущий -> Exited/Failed
    let died_slot = procs::current_slot();
    procs::finish_current(ok, code as u32);
    // планировщик: Ready-сосед?
    let died = died_slot.unwrap_or(0);
    if let Some(nx) = procs::pick_next(died) {
        load_ctx_into(fr, nx);
        write_cr3(procs::cr3_at(nx));
        procs::adopt_next(nx); // Ready -> Run, CURRENT_PID = pid(nx)
        // rax = 0 поставит abi_dispatch (pending syscall соседа - его yield)
        return;
    }
    leave_task(); // -> ! : CR3 ядра + return_to_kernel
}

// ---------- пути выхода в ядро ----------

/// Результат launch()'а по статикам (kernel) или паника (host).
unsafe fn collect_result() -> LaunchResult {
    if R_EXITED {
        return LaunchResult::Exited(R_CODE);
    }
    if R_KILLED {
        return LaunchResult::Killed(R_SLOT, R_ADDR);
    }
    if R_VECTOR != 0 {
        return LaunchResult::Faulted(R_VECTOR, R_ERR, R_RIP);
    }
    LaunchResult::Faulted(0, 0, 0) // не должен случиться
}

#[cfg(target_os = "linux")]
unsafe fn leave_task() -> ! {
    // host: выносим результат паникой - тест ловит и разбирает
    std::panic::panic_any((
        R_EXITED,
        R_KILLED,
        R_CODE,
        R_VECTOR,
        R_ERR,
        R_RIP,
        R_SLOT,
        R_ADDR,
    ))
}

#[cfg(not(target_os = "linux"))]
unsafe fn leave_task() -> ! {
    core::arch::asm!(
        // 18б: последним ушедшим процессом вернуть таблицы ядра -
        // дальнейший Rust-код ядра (сборка результатов, печать) идёт
        // под K_CR3, а не под таблицей умершего процесса
        "mov rax, [rip+K_CR3]",
        "mov cr3, rax",
        "jmp {}",
        sym lowlevel::return_to_kernel,
        options(noreturn)
    );
}

// ---------- вход в ring 3 ----------

#[cfg(not(target_os = "linux"))]
unsafe fn enter_user(rip: u64, rsp: u64, version: u64) {
    lowlevel::enter_user(rip, rsp, version);
}

#[cfg(target_os = "linux")]
unsafe fn enter_user(_rip: u64, _rsp: u64, _version: u64) {
    std::panic::panic_any("enter_user на host не выполняется");
}

/// Запускает байты программы в ring 3 (18б: в СОБСТВЕННОЙ таблице
/// страниц - как launch_multi, см. build_proc_table). Хвост первого
/// сектора после программы - нулями: байт 0x00 у x86 = add [rax], al
/// при RAX=0, а адрес 0 - supervisor-страница -> гарантированный PF,
/// если исполнение ушло за конец программы. Фрейм и таблица
/// возвращаются в стеки свободных после завершения.
pub unsafe fn launch(bytes: &[u8]) -> LaunchResult {
    if bytes.is_empty() || bytes.len() as u64 > PROG_MAX {
        return LaunchResult::NotLoaded("razmer");
    }
    unsafe {
        // сброс статусов предыдущего запуска - ДО host-гварда:
        // host-тест t4.2 проверяет, что launch сбросил аргументы
        R_EXITED = false;
        R_KILLED = false;
        R_CODE = 0;
        R_VECTOR = 0;
        R_ERR = 0;
        R_RIP = 0;
        R_SLOT = 0;
        R_ADDR = 0;
        // аргументы: без явного set_launch_args запуск БЕЗ аргументов -
        // старая строка предыдущего run не должна дожить до нового
        ARGS_LEN = 0;
        // 18б, host-гвард: тело запуска трогает пейджинг (build_proc_table
        // читает K_PML4, которого на host нет) - паникуем до него, чтобы
        // тест t4.1 получил панику, а не сегфолт
        #[cfg(target_os = "linux")]
        {
            std::panic::panic_any("launch на host не выполняется (paging)");
        }
        #[cfg(not(target_os = "linux"))]
        {
            let f = alloc_user_frame();
            if f == 0 {
                return LaunchResult::NotLoaded("pamyat");
            }
            let t = build_proc_table(f);
            if t == 0 {
                free_pair(f, 0, 0, 0);
                return LaunchResult::NotLoaded("tablicy");
            }
            // контент - под CR3 процесса (VMA 0x300000 -> его личный фрейм)
            write_cr3(t);
            copy_prog_under(bytes);
            enter_user(PROG_ADDR, USER_STACK_TOP, ABI_VERSION);
            let r = collect_result();
            free_pair(f, t, 0, 0);
            r
        }
    }
}

// ---------- 18б: кооперативная многозадачность ----------

/// Копия программы в адресное пространство процесса: под CR3 процесса
/// VMA 0x300000 указывает на его личные страницы (фрейм 0x400000+).
/// Хвост сектора - нулями (стоп-пад runaway-кода, как в launch).
unsafe fn copy_prog_under(bytes: &[u8]) {
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), PROG_ADDR as *mut u8, bytes.len());
        let tail = PROG_ADDR + bytes.len() as u64;
        let sector_end = (PROG_ADDR + 512) & !511;
        if tail < sector_end {
            core::ptr::write_bytes(tail as *mut u8, 0, (sector_end - tail) as usize);
        }
    }
}

/// 4 страницы (PML4+PDPT+PD+PT) из пула таблиц процессов.
unsafe fn alloc_proc_pages() -> u64 {
    unsafe {
        if TAB_FREE_N > 0 {
            TAB_FREE_N -= 1;
            return TAB_FREE[TAB_FREE_N];
        }
        let base = PROC_TAB_NEXT;
        if base + 0x4000 > PROC_TAB_POOL_END {
            return 0; // пул исчерпан (8 процессов)
        }
        PROC_TAB_NEXT += 0x4000;
        base
    }
}

/// 2MiB-пользовательский фрейм из арены 0x400000..0x2000000.
unsafe fn alloc_user_frame() -> u64 {
    unsafe {
        if FRAME_FREE_N > 0 {
            FRAME_FREE_N -= 1;
            return FRAME_FREE[FRAME_FREE_N];
        }
        let f = USER_FRAME_NEXT;
        if f + 0x20_0000 > USER_FRAME_END {
            return 0;
        }
        USER_FRAME_NEXT += 0x20_0000;
        f
    }
}

/// Возврат ресурсов пары в стеки свободных (после её завершения).
unsafe fn free_pair(f1: u64, t1: u64, f2: u64, t2: u64) {
    unsafe {
        if f1 != 0 && FRAME_FREE_N < 8 {
            FRAME_FREE[FRAME_FREE_N] = f1;
            FRAME_FREE_N += 1;
        }
        if f2 != 0 && FRAME_FREE_N < 8 {
            FRAME_FREE[FRAME_FREE_N] = f2;
            FRAME_FREE_N += 1;
        }
        if t1 != 0 && TAB_FREE_N < 8 {
            TAB_FREE[TAB_FREE_N] = t1;
            TAB_FREE_N += 1;
        }
        if t2 != 0 && TAB_FREE_N < 8 {
            TAB_FREE[TAB_FREE_N] = t2;
            TAB_FREE_N += 1;
        }
    }
}

/// Таблица страниц процесса: копия таблиц ядра, где ПЕРЕПРИСВАИВАЕТСЯ
/// ВСЯ ЦЕПОЧКА (18б, поймано в QEMU: без этого PDPT[0] копии указывал
/// на stage2-шный PD - патч PD[1] делался в осиротевшей странице, все
/// процессы жили в общем identity-пространстве: в t2 копия privet
/// затирала байты dvoe в физических 0x300000, P1 падал #UD на первом
/// fetch, тест "изоляция смерти" - FAIL без единой печати):
///   PML4[0] -> НАША копия PDPT;  PDPT[0] -> НАША копия PD;
///   PD[1] -> НАШ PT (4K-страницы). U/S СТОИТ НА УРОВНЕ PD[1] (U/S -
/// AND по всем уровням: без него все страницы под PT - supervisor,
/// и программа в ring 3 ловит #PF на первом же fetch):
///   PT[0..30) - образ ядра 0x200000-0x21E000 supervisor (P|W, U/S=0);
///   PT[30..256) - дыра 0x21E000-0x300000 (отсутствуют);
///   PT[256..512) - пользовательская зона 0x300000-0x400000 (P|W|U)
///   на личный 2MiB-фрейм. Возвращает CR3 процесса; 0 - пул исчерпан.
unsafe fn build_proc_table(frame: u64) -> u64 {
    unsafe {
        let base = alloc_proc_pages();
        if base == 0 {
            return 0;
        }
        let pml4 = base;
        let pdpt = base + 0x1000;
        let pd = base + 0x2000;
        let pt = base + 0x3000;
        copy_page(pml4, K_PML4);
        copy_page(pdpt, K_PDPT);
        copy_page(pd, K_PD);
        zero_page(pt);
        // переприсваиваем цепочку на СВОИ копии (P|W|U, как в 17c-контракте)
        let pml4e = pml4 as *mut u64;
        pml4e.write_volatile(pdpt | 0x07); // PML4[0] -> наша копия PDPT
        let pdpte = pdpt as *mut u64;
        pdpte.write_volatile(pd | 0x07); // PDPT[0] -> наша копия PD
        let pde = (pd as *mut u64).add(1);
        pde.write_volatile(pt | 0x07); // PD[1] -> наш PT; U/S обязан быть
        // здесь: без него ВСЕ страницы под PT - supervisor
        let pte = pt as *mut u64;
        // PT[0..30): образ ядра - supervisor identity (P|W, U/S=0)
        for i in 0..KERN_PAGES {
            pte.add(i as usize).write_volatile((0x20_0000 + i * 0x1000) | 0x03);
        }
        // PT[30..256): дыра 0x21E000-0x300000 - нули (отсутствуют)
        // PT[256..512): пользовательская зона - личный фрейм (P|W|U)
        for i in USER_PT_FIRST..512u64 {
            let off = (i - USER_PT_FIRST) * 0x1000;
            pte.add(i as usize).write_volatile((frame + off) | 0x07);
        }
        pml4
    }
}

/// Обнуление страницы 4 КиБ volatile-циклом.
unsafe fn zero_page(page: u64) {
    unsafe {
        let p = page as *mut u64;
        for i in 0..512 {
            p.add(i).write_volatile(0);
        }
    }
}

/// Копия страницы 4 КиБ volatile-циклом (memcpy снизится в вызов,
/// а наш memcpy - volatile-цикл; для таблиц страниц важно видеть
/// записи сразу).
unsafe fn copy_page(dst: u64, src: u64) {
    unsafe {
        let d = dst as *mut u64;
        let s = src as *const u64;
        for i in 0..512 {
            d.add(i).write_volatile(s.add(i).read_volatile());
        }
    }
}

/// Синтетический контекст первого запуска (как контракт enter_user):
/// RBX = версия ABI, rip = PROG_ADDR, cs/ss = user, rflags = IF=1
/// (18в: процессы живут с включёнными прерываниями - их вытесняет
/// таймер; ядро после выхода из ring 3 опять IF=0 - interrupt gate),
/// rsp = верх стека юзера. Порядок полей = Frame.
fn synthetic_ctx() -> [u64; procs::CTX_WORDS] {
    let mut ctx = [0u64; procs::CTX_WORDS];
    // индексы: 13=rbx, 17=rip, 18=cs, 19=rflags, 20=rsp, 21=ss
    ctx[13] = ABI_VERSION;
    ctx[17] = PROG_ADDR;
    ctx[18] = 0x23;
    ctx[19] = 0x202;
    ctx[20] = USER_STACK_TOP;
    ctx[21] = 0x1B;
    ctx
}

/// Запуск ДВУХ программ с собственными адресными пространствами
/// (18б). P1 стартует сразу (enter_user под CR3 P1), P2 - Ready с
/// синтетическим контекстом: планировщик даст ему CPU при первом
/// yield P1 или после её выхода/падения. Возвращает (pid1, pid2,
/// результат ПОСЛЕДНЕГО завершившегося); результаты обоих читайте
/// из таблицы (procs::state_at/exit_code_at) - main печатает по PCB.
/// Аргументы - личные (слот 14 читает из PCB текущего процесса).
/// Фреймы и таблицы пары возвращаются в стеки свободных после
/// завершения ОБЕИХ (enter_user вернулся = живых нет).
pub unsafe fn launch_multi(
    n1: &[u8],
    b1: &[u8],
    a1: &[u8],
    n2: &[u8],
    b2: &[u8],
    a2: &[u8],
) -> (u32, u32, LaunchResult) {
    unsafe {
        for b in [b1, b2] {
            if b.is_empty() || b.len() as u64 > PROG_MAX {
                return (0, 0, LaunchResult::NotLoaded("razmer"));
            }
        }
        let pid1 = procs::spawn(n1, 0);
        if pid1 == 0 {
            return (0, 0, LaunchResult::NotLoaded("tablica polna"));
        }
        let pid2 = procs::spawn(n2, 0);
        if pid2 == 0 {
            procs::finish(pid1, false, 0);
            return (pid1, 0, LaunchResult::NotLoaded("tablica polna"));
        }
        let s1 = procs::slot_by_pid(pid1).unwrap_or(0);
        let s2 = procs::slot_by_pid(pid2).unwrap_or(0);
        let f1 = alloc_user_frame();
        let f2 = alloc_user_frame();
        if f1 == 0 || f2 == 0 {
            free_pair(f1, 0, f2, 0);
            procs::finish(pid1, false, 0);
            procs::finish(pid2, false, 0);
            return (pid1, pid2, LaunchResult::NotLoaded("pamyat"));
        }
        let t1 = build_proc_table(f1);
        let t2 = build_proc_table(f2);
        if t1 == 0 || t2 == 0 {
            free_pair(f1, t1, f2, t2);
            procs::finish(pid1, false, 0);
            procs::finish(pid2, false, 0);
            return (pid1, pid2, LaunchResult::NotLoaded("tablicy"));
        }
        procs::set_frame(s1, f1);
        procs::set_frame(s2, f2);
        procs::set_cr3(s1, t1);
        procs::set_cr3(s2, t2);
        // контент программ - каждый в СВОЙ фрейм (под своим CR3)
        write_cr3(t1);
        copy_prog_under(b1);
        write_cr3(t2);
        copy_prog_under(b2);
        // личные аргументы (пока CURRENT=pid2 - пишем по слотам напрямую)
        procs::set_args_at(s1, a1);
        procs::set_args_at(s2, a2);
        // P2 - Ready с синтетическим контекстом (ещё не стартовал)
        procs::set_ctx(s2, &synthetic_ctx());
        procs::set_state(s2, procs::PState::Ready);
        // CURRENT и Run - у стартующего P1
        procs::make_current(s1);
        procs::set_state(s1, procs::PState::Run);
        // сброс статусов результата предыдущего запуска
        R_EXITED = false;
        R_KILLED = false;
        R_CODE = 0;
        R_VECTOR = 0;
        R_ERR = 0;
        R_RIP = 0;
        R_SLOT = 0;
        R_ADDR = 0;
        // старт P1 под его CR3 (iretq в кольцо 3)
        write_cr3(t1);
        enter_user(PROG_ADDR, USER_STACK_TOP, ABI_VERSION);
        let r = collect_result();
        // оба процесса мертвы: вернуть фреймы и таблицы в стеки
        free_pair(f1, t1, f2, t2);
        (pid1, pid2, r)
    }
}

// ---------- низкоуровневый asm (только ядро) ----------

#[cfg(not(target_os = "linux"))]
mod lowlevel {
    // Символы для asm: GDT_DESC/IDT_DESC объявлены в super с
    // #[no_mangle]; KRN_RSP - прямо здесь (в asm).
    core::arch::global_asm! { "
// --- 17a: stubs прерываний (Intel syntax, LLVM-макросов нет -
// все вектора явно) ---
// ЗАГОЛУШКИ ОБЯЗАНЫ БЫТЬ ГЛОБАЛЬНЫМИ: ссылки на vec_N идут из
// vec_table() в ДРУГОМ codegen unit, а метка без .global - локальный
// символ объекта -> rust-lld не сшивает (проверено сборкой 17a)
.global vec_0, vec_1, vec_2, vec_3, vec_4, vec_5, vec_6, vec_7
.global vec_8, vec_9, vec_10, vec_11, vec_12, vec_13, vec_14, vec_15
.global vec_16, vec_17, vec_18, vec_19, vec_20, vec_21, vec_22, vec_23
.global vec_24, vec_25, vec_26, vec_27, vec_28, vec_29, vec_30, vec_31
.global vec_32, vec_unknown, vec_syscall
vec_0:
    push 0
    push 0
    jmp isr_common
vec_1:
    push 0
    push 1
    jmp isr_common
vec_2:
    push 0
    push 2
    jmp isr_common
vec_3:
    push 0
    push 3
    jmp isr_common
vec_4:
    push 0
    push 4
    jmp isr_common
vec_5:
    push 0
    push 5
    jmp isr_common
vec_6:
    push 0
    push 6
    jmp isr_common
vec_7:
    push 0
    push 7
    jmp isr_common
vec_8:
    push 8                  // DF: CPU сам пушил errcode
    jmp isr_common
vec_9:
    push 0
    push 9
    jmp isr_common
vec_10:
    push 10                 // TS: errcode есть
    jmp isr_common
vec_11:
    push 11                 // NP: errcode есть
    jmp isr_common
vec_12:
    push 12                 // SS: errcode есть
    jmp isr_common
vec_13:
    push 13                 // GP: errcode есть
    jmp isr_common
vec_14:
    push 14                 // PF: errcode есть
    jmp isr_common
vec_15:
    push 0
    push 15
    jmp isr_common
vec_16:
    push 0
    push 16
    jmp isr_common
vec_17:
    push 17                 // AC: errcode есть
    jmp isr_common
vec_18:
    push 0
    push 18
    jmp isr_common
vec_19:
    push 0
    push 19
    jmp isr_common
vec_20:
    push 20                 // CP: errcode есть
    jmp isr_common
vec_21:
    push 0
    push 21
    jmp isr_common
vec_22:
    push 0
    push 22
    jmp isr_common
vec_23:
    push 0
    push 23
    jmp isr_common
vec_24:
    push 0
    push 24
    jmp isr_common
vec_25:
    push 0
    push 25
    jmp isr_common
vec_26:
    push 0
    push 26
    jmp isr_common
vec_27:
    push 0
    push 27
    jmp isr_common
vec_28:
    push 0
    push 28
    jmp isr_common
vec_29:
    push 0
    push 29
    jmp isr_common
vec_30:
    push 0
    push 30
    jmp isr_common
vec_31:
    push 0
    push 31
    jmp isr_common
// 18в: IRQ0 - таймер (PIC remap на 0x20). Без errcode: push 0.
vec_32:
    push 0
    push 32
    jmp isr_common
vec_unknown:
    push 0
    push 255
    jmp isr_common
vec_syscall:
    push 0
    push 48                 // = 0x30
    jmp isr_common

// общий вход: push 15 GPR, rbp = фрейм, call Rust, restore, iret
isr_common:
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rbp, rsp
    mov rdi, rbp
    and rsp, -16
    call intr_entry
    mov rsp, rbp
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16             // vector + errcode
    // 17d.1: перезагрузка сегментов с ЗАЩИТОЙ RAX. Раньше mov ax, 0x1B
    // стоял ПОСЛЕ pop rax и затирал РЕЗУЛЬТАТ syscall: по x86-64 запись
    // в ax обнуляет старшие биты, RAX становился 0x1B = 27 - ВСЕ слоты
    // отдавали программе 27 вместо значения (размер файла, свободные
    // блоки, код клавиши, слот 14). До 17d никто в ring 3 не читал
    // возврат, поэтому баг молчал с 17a.
    push rax
    mov ax, 0x1B            // сегменты юзера (в LM атрибуты не проверяются)
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    pop rax
    iretq

// --- запуск программы в ring 3 ---
// rdi = rip, rsi = rsp, rdx = версия ABI; callee-saved в стек.
.global enter_user
enter_user:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rip+KRN_RSP], rsp
    sub rsp, 40
    mov [rsp], rdi          // rip
    mov word ptr [rsp+8], 0x23  // cs = 0x20 | RPL3
    mov qword ptr [rsp+16], 0x202 // rflags: IF=1 (18в - вытеснение)
    mov [rsp+24], rsi       // rsp юзера
    mov word ptr [rsp+32], 0x1B // ss
    mov r8, rdx
    xor rax, rax
    xor rcx, rcx
    xor rdx, rdx
    xor rdi, rdi
    xor rsi, rsi
    mov rbx, r8             // RBX = версия ABI (контракт 17a)
    xor r8, r8
    xor r9, r9
    xor r10, r10
    xor r11, r11
    xor r12, r12
    xor r13, r13
    xor r14, r14
    xor r15, r15
    mov ax, 0x1B
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    iretq

// --- возврат в ядро (exit/падение/убита) ---
.global return_to_kernel
return_to_kernel:
    mov rsp, [rip+KRN_RSP]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    xor eax, eax
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    ret

.global KRN_RSP
KRN_RSP:
    .quad 0

// --- lgdt + перезагрузка сегментов + ltr ---
.global load_gdt_asm
load_gdt_asm:
    lgdt [rip+GDT_DESC]
    push 0x08
    lea rax, [rip+.flush]
    push rax
    retfq
.flush:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    mov ax, 0x28
    ltr ax
    ret

// --- lidt ---
.global load_idt_asm
load_idt_asm:
    lidt [rip+IDT_DESC]
    ret
" }

    extern "C" {
        fn vec_0();
        fn vec_1();
        fn vec_2();
        fn vec_3();
        fn vec_4();
        fn vec_5();
        fn vec_6();
        fn vec_7();
        fn vec_8();
        fn vec_9();
        fn vec_10();
        fn vec_11();
        fn vec_12();
        fn vec_13();
        fn vec_14();
        fn vec_15();
        fn vec_16();
        fn vec_17();
        fn vec_18();
        fn vec_19();
        fn vec_20();
        fn vec_21();
        fn vec_22();
        fn vec_23();
        fn vec_24();
        fn vec_25();
        fn vec_26();
        fn vec_27();
        fn vec_28();
        fn vec_29();
        fn vec_30();
        fn vec_31();
        fn vec_32();
        fn vec_unknown();
        fn vec_syscall();
        pub fn enter_user(rip: u64, rsp: u64, version: u64);
        pub fn return_to_kernel();
        pub fn load_gdt_asm();
        pub fn load_idt_asm();
    }

    /// Таблица хендлеров для fill_idt (адреса stub'ов; строится в
    /// рантайме - cast fn->usize в const eval запрещён):
    /// 0..31 - исключения, 32 - таймер IRQ0 (18в), 33 - generic,
    /// 34 - syscall.
    pub fn vec_table() -> [usize; 35] {
        fn fa(f: unsafe extern "C" fn()) -> usize {
            f as usize
        }
        [
            fa(vec_0),
            fa(vec_1),
            fa(vec_2),
            fa(vec_3),
            fa(vec_4),
            fa(vec_5),
            fa(vec_6),
            fa(vec_7),
            fa(vec_8),
            fa(vec_9),
            fa(vec_10),
            fa(vec_11),
            fa(vec_12),
            fa(vec_13),
            fa(vec_14),
            fa(vec_15),
            fa(vec_16),
            fa(vec_17),
            fa(vec_18),
            fa(vec_19),
            fa(vec_20),
            fa(vec_21),
            fa(vec_22),
            fa(vec_23),
            fa(vec_24),
            fa(vec_25),
            fa(vec_26),
            fa(vec_27),
            fa(vec_28),
            fa(vec_29),
            fa(vec_30),
            fa(vec_31),
            fa(vec_32),
            fa(vec_unknown),
            fa(vec_syscall),
        ]
    }
}

#[cfg(target_os = "linux")]
mod lowlevel {
    /// Host: таблица заглушек (fill_idt/tables_sane тестируются чисто).
    pub fn vec_table() -> [usize; 35] {
        [0; 35]
    }
}

// ---------- точка входа прерываний (вызывает isr_common) ----------

// C-unwind (а не C): на host leave_task паникует ИЗ intr_entry и
// раскрутка проходит через этот фрейм; extern "C" = nounwind ->
// "panic in a function that cannot unwind" и аборт теста. В ядре
// вызывающий asm (call intr_entry) и вызовка не меняются, а паник-путь
// ядра останавливается на hlt - раскрутки нет и там.
#[no_mangle]
pub extern "C-unwind" fn intr_entry(f: *mut Frame) {
    unsafe {
        let fr = &mut *f;
        if fr.vector == VEC_SYSCALL {
            abi_dispatch(fr); // вернётся в ring 3 (или leave_task)
            return;
        }
        if fr.vector == VEC_TIMER {
            timer_tick(fr); // EOI + тик; вытеснение - только из ring 3
            return;
        }
        if fr.cs & 3 != 0 {
            // падение ring 3: 18б - живым соседям CPU, последнему -
            // return_to_kernel (статики - для collect_result)
            task_exit(fr, false, 0, 0, 0, fr.vector, fr.err);
            return;
        }
        // падение ЯДРА: дамп и стоп (IF=0; отладка - по дампу)
        let msg = format!(
            "KERNEL FAULT vec={} {} err={:x} rip={:x} cs={:x}",
            fr.vector,
            fault_name(fr.vector),
            fr.err,
            fr.rip,
            fr.cs
        );
        (scr().fault)(&msg);
        loop {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }
}

// ---------- 18в: таймер и вытесняющий планировщик ----------

/// Тики PIT с момента init_timer (10 мс каждый); читается слотом 9
/// (S_UPTIME) и boot-тестом.
static mut TICKS: u64 = 0;

pub fn timer_ticks() -> u64 {
    unsafe { core::ptr::addr_of!(TICKS).read_volatile() }
}

#[inline]
unsafe fn outb(port: u16, v: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack));
}

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx", in("dx") port, lateout("al") v, options(nomem, nostack));
    v
}

/// Тик таймера (вектор 32): EOI контроллеру, инкремент счётчика.
/// Из ring 3 - ВЫТЕСНЕНИЕ: контекст текущего в PCB, Ready-соседу -
/// CPU (тот же механизм, что у yield; отличий два - никакой семантики
/// syscall'а: rax у соседа остаётся его собственным, и отсутствие
/// холостой ветки быть не может - current_slot существует, раз тик
/// пришёл из ring 3 под CURRENT_PID). Из ring 0 (IF=1 в ядре!) -
/// ТОЛЬКО EOI и счётчик: обработчик не трогает ни PCB, ни экран,
/// ни ATA - вложенные прерывания безопасны, гонок нет.
unsafe fn timer_tick(fr: &mut Frame) {
    unsafe {
        outb(0x20, 0x20); // EOI master
        core::ptr::addr_of_mut!(TICKS).write_volatile(TICKS.wrapping_add(1));
        if fr.cs & 3 == 0 {
            return; // прерывание в ядре - не вытесняем
        }
        let cur = match procs::current_slot() {
            Some(i) => i,
            None => return, //CURRENT_PID умер между гейтом и сюда - холостой
        };
        save_ctx_from(fr, cur);
        match procs::pick_next(cur) {
            Some(nx) => {
                procs::switch_to(cur, nx); // cur Run->Ready, nx Ready->Run
                load_ctx_into(fr, nx);
                write_cr3(procs::cr3_at(nx));
            }
            None => {
                // соседей нет: продолжаем текущий (контекст вернём как был)
                load_ctx_into(fr, cur);
            }
        }
    }
}

/// Инициализация таймера 18в: remap PIC (master IRQ0-7 -> 0x20-0x27,
/// slave -> 0x28-0x2F; иначе IRQ0 приходит вектором 8 - #DF!), маска
/// "только IRQ0" (клавиатура и ATA по-прежнему опрашиваются polling'ом),
/// PIT канал 0, режим 2, 100 Гц, и ВКЛЮЧЕНИЕ ПРЕРЫВАНИЙ (sti).
/// IF=1 остаётся навсегда: тики приходят и в ядро (там только EOI),
/// процессы в ring 3 вытесняются. Самопроверка: маска читается назад,
/// первый тик приходит за спин-ожидание (< 50 мс при 100 Гц).
#[cfg(not(target_os = "linux"))]
pub fn init_timer() -> bool {
    unsafe {
        const PIT_DIV: u16 = 11932; // 1193182/100
        // ICW1: каскад, нужен ICW4
        outb(0x20, 0x11);
        outb(0xA0, 0x11);
        // ICW2: базы векторов (это и есть remap: без него IRQ0 = вектор 8)
        outb(0x21, 0x20);
        outb(0xA1, 0x28);
        // ICW3: slave на линии IRQ2; slave - идентификатор 2
        outb(0x21, 0x04);
        outb(0xA1, 0x02);
        // ICW4: режим 8086
        outb(0x21, 0x01);
        outb(0xA1, 0x01);
        // маски: открыт ТОЛЬКО IRQ0 (bit0=0); клавиатура/ATA - polling
        outb(0x21, 0xFE);
        outb(0xA1, 0xFF);
        if inb(0x21) != 0xFE {
            return false; // маска не прочиталась назад - портов нет
        }
        // PIT канал 0: ло/хи байт, режим 2 (rate generator)
        outb(0x43, 0x34);
        outb(0x40, (PIT_DIV & 0xFF) as u8);
        outb(0x40, (PIT_DIV >> 8) as u8);
        // IF=1 - с этого момента таймер живёт всегда
        core::arch::asm!("sti", options(nomem, nostack));
        // самопроверка: тик придёт за < 50 мс (50 млн простых итераций)
        let t0 = timer_ticks();
        let mut spins: u64 = 0;
        while timer_ticks() == t0 && spins < 50_000_000 {
            core::hint::spin_loop();
            spins += 1;
        }
        timer_ticks() > t0
    }
}

/// Host: таймер не существует (QEMU-песочница не грузит ядро).
#[cfg(target_os = "linux")]
pub fn init_timer() -> bool {
    false
}

// ---------- инициализация защиты ----------

/// Строит и загружает GDT/IDT/TSS. true = всё на месте
/// (чистые проверки таблиц + self-check sgdt/sidt/str).
#[cfg(not(target_os = "linux"))]
pub fn init_protection() -> bool {
    unsafe {
        fill_gdt();
        set_tss_desc();
        TSS.rsp0 = RSP0_TOP;
        TSS.ist1 = IST1_TOP;
        let gbase = core::ptr::addr_of!(GDT) as u64;
        set_desc_bytes(&mut *core::ptr::addr_of_mut!(GDT_DESC), gbase, (GDT_BYTES - 1) as u16);
        fill_idt(&lowlevel::vec_table());
        let ibase = core::ptr::addr_of!(IDT) as u64;
        set_desc_bytes(&mut *core::ptr::addr_of_mut!(IDT_DESC), ibase, (IDT_LEN * 16 - 1) as u16);
        // ЧИСТАЯ проверка ДО lgdt: после ltr CPU ставит busy-бит в
        // дескрипторе TSS (тип 0x89 -> 0x8B) и сверки GDT[5] с эталоном
        // перестают сходиться (поймано в QEMU: tables_sane=0 при живых
        // таблицах). На host ltr не выполняется - порядок не важен.
        if !tables_sane() {
            return false;
        }
        lowlevel::load_gdt_asm();
        lowlevel::load_idt_asm();
        // 17c-фикс: stage2 входит с CR4.OSFXSR=0 - первая SSE-инструкция
        // Rust-кода (movups-копия Box::new в main) ловит #UD ещё до t1.
        // Контекст FPU не переключается (программы без float), поэтому
        // включение OSFXSR|OSXMMEXCPT здесь безопасно.
        {
            let mut cr4: u64 = 0;
            core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
            cr4 |= 0x600; // OSFXSR (bit 9) | OSXMMEXCPT (bit 10)
            core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack));
        }
        // 17c-фикс: страницы. Контракт 17a - "PD[1] (0x200000-0x400000)
        // - U/S, остальное supervisor" - обеспечивает STAGE2, но у части
        // сборок stage2 лист supervisor (поймано в QEMU: e=0005 на
        // первом же fetch). Гарантируем U/S на PML4[0]/PDPT[0]/PD[1]
        // (права U/S - AND по всем уровням!) + сброс TLB перечитыванием
        // CR3. Расщепка не нужна: весь PD[1] юзерский.
        {
            let mut cr3: u64 = 0;
            core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
            let cr3 = cr3 & 0x000F_FFFF_FFFF_F000;
            let pml4 = cr3 as *mut u64;
            let e0 = pml4.read_volatile();
            if e0 & 1 != 0 {
                let pdpt = (e0 & 0x000F_FFFF_FFFF_F000) as *mut u64;
                let e1 = pdpt.read_volatile();
                if e1 & 1 != 0 && e1 & 0x80 == 0 {
                    pml4.write_volatile(e0 | 0x04);
                    pdpt.write_volatile(e1 | 0x04);
                    let pd = (e1 & 0x000F_FFFF_FFFF_F000) as *mut u64;
                    let pde = pd.add(1).read_volatile(); // PD[1]: 0x200000-0x400000
                    if pde & 1 != 0 {
                        pd.add(1).write_volatile(pde | 0x04);
                    }
                    // 18б: запомнить таблицы ядра - launch_multi копирует
                    // их для каждого процесса (identity + свой PD[1]).
                    // Адреса по маске: e0 = содержимое PML4[0] (адрес
                    // PDPT), e1 = содержимое PDPT[0] (адрес PD).
                    K_CR3 = cr3;
                    K_PML4 = cr3;
                    K_PDPT = e0 & 0x000F_FFFF_FFFF_F000;
                    K_PD = e1 & 0x000F_FFFF_FFFF_F000;
                    core::arch::asm!(
                        "mov {t}, cr3",
                        "mov cr3, {t}",
                        t = out(reg) _,
                        options(nostack)
                    );
                }
            }
        }
        loaded_check()
    }
}

#[cfg(target_os = "linux")]
pub fn init_protection() -> bool {
    unsafe {
        fill_gdt();
        set_tss_desc();
        TSS.rsp0 = RSP0_TOP;
        TSS.ist1 = IST1_TOP;
        let gbase = core::ptr::addr_of!(GDT) as u64;
        set_desc_bytes(&mut *core::ptr::addr_of_mut!(GDT_DESC), gbase, (GDT_BYTES - 1) as u16);
        fill_idt(&lowlevel::vec_table());
        let ibase = core::ptr::addr_of!(IDT) as u64;
        set_desc_bytes(&mut *core::ptr::addr_of_mut!(IDT_DESC), ibase, (IDT_LEN * 16 - 1) as u16);
        tables_sane()
    }
}

/// Self-check уже загруженных таблиц: sgdt/sidt видят наши
/// дескрипторы, TR = 0x28.
#[cfg(not(target_os = "linux"))]
unsafe fn loaded_check() -> bool {
    static mut SGDT_OUT: [u8; 10] = [0; 10];
    static mut SIDT_OUT: [u8; 10] = [0; 10];
    unsafe {
        let mut tr: u16 = 0;
        core::arch::asm!(
            "sgdt [{}]",
            in(reg) core::ptr::addr_of_mut!(SGDT_OUT) as *mut u8,
            options(nostack)
        );
        core::arch::asm!(
            "sidt [{}]",
            in(reg) core::ptr::addr_of_mut!(SIDT_OUT) as *mut u8,
            options(nostack)
        );
        core::arch::asm!("str {0:x}", out(reg) tr, options(nomem, nostack));
        let gbase = core::ptr::addr_of!(GDT) as u64;
        let ibase = core::ptr::addr_of!(IDT) as u64;
        let mut gdesc = [0u8; 10];
        set_desc_bytes(&mut gdesc, gbase, (GDT_BYTES - 1) as u16);
        let mut idesc = [0u8; 10];
        set_desc_bytes(&mut idesc, ibase, (IDT_LEN * 16 - 1) as u16);
        // sgdt/sidt вернули ровно наши лимиты и базы, TR = 0x28
        tr == SEL_TSS
            && SGDT_OUT[0] == gdesc[0]
            && SGDT_OUT[1] == gdesc[1]
            && SGDT_OUT[2..10] == gdesc[2..10]
            && SIDT_OUT[0] == idesc[0]
            && SIDT_OUT[1] == idesc[1]
            && SIDT_OUT[2..10] == idesc[2..10]
    }
}

// ---------- 17c: вход в ядро со СВОИМ выровненным стеком ----------

/// stage2 передаёт управление на СВОЁМ стеке (0x8ffxx) с
/// невыровненным RSP: Rust-код предполагает ABI-выравнивание
/// (RSP ≡ 0 mod 16 в точках movaps на rsp) - первый же movaps
/// (kputdec/Box-копия) ловил #GP(0). asm_start - настоящий entry
/// (header в main.rs): переключает на свой стек 32 КиБ и вызывает
/// _start; enter_user затем сохранит KRN_RSP уже на новом стеке.
#[repr(C, align(16))]
struct KernelStack([u8; 32768]);
#[no_mangle]
static mut KSTACK: KernelStack = KernelStack([0; 32768]);

core::arch::global_asm! {
    ".section .text",
    ".globl asm_start",
    "asm_start:",
    // 18б, ИСПРАВЛЕНИЕ: НЕ релоцировать! Ядро собрано не-PIC: LLVM
    // ставит АБСОЛЮТНЫЕ ссылки на статики/.rodata (mov rdi, imm32
    // по адресам линковки 0x20xxxx). Копия образа на 0x100000
    // рассыпается (проверено на железе: копия стартовала, диагностика
    // A/B горела, ядро висело до первой печати). Ядро живёт на
    // 0x200000 как раньше; изоляция ring 3 - пейджингом процессов
    // (build_proc_table: образ ядра supervisor-identity в каждой
    // таблице, программа с 0x300000 на личных страницах U/S).
    // 17d.1: .bss НЕ входит в плоский образ (objcopy -O binary кладёт
    // только секции с содержимым), а stage2 про него не знает - все
    // "нулевые" статики стартуют с МУСОРА из RAM. У ring3 это дало
    // ARGS_LEN=27: слот 14 копировал 27 байт мусора, exit 69 вместо
    // 42. Обнуляем по границам из линкер-скрипта ДО любого Rust-кода.
    "cld",
    "xor eax, eax",
    "lea rdi, [rip+__bss_start]",
    "lea rcx, [rip+__bss_end]",
    "sub rcx, rdi",
    "rep stosb",
    "lea rsp, [rip+KSTACK+32768]", // верх, выравнивание 16
    "mov word ptr [0xB8000], 0x0F41", // 17c-диагностика: "A" = asm_start жив
    "xor ebp, ebp",
    "call _start",                 // не возвращает (-> !)
    "1: cli",
    "hlt",
    "jmp 1b",
}

extern "C" {
    /// Настоящий entry ядра (asm выше), ставится в header в main.rs.
    pub fn asm_start() -> !;
}


// ---------- 17c: mem-интринсики для линкера ----------
// Кастомный таргет без libc: memcpy/memmove/memset/memcmp некому
// дать. Реализация volatile-циклами - иначе LLVM снизит тело
// обратно в вызов memcpy и получится бесконечная рекурсия.

#[no_mangle]
pub extern "C" fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    unsafe {
        let mut i = 0usize;
        while i < n {
            core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i)));
            i += 1;
        }
        dst
    }
}

#[no_mangle]
pub extern "C" fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    unsafe {
        let mut i = 0usize;
        if (dst as usize) < (src as usize) || (dst as usize) >= (src as usize + n) {
            while i < n {
                core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i)));
                i += 1;
            }
        } else {
            i = n;
            while i > 0 {
                i -= 1;
                core::ptr::write_volatile(dst.add(i), core::ptr::read_volatile(src.add(i)));
            }
        }
        dst
    }
}

#[no_mangle]
pub extern "C" fn memset(dst: *mut u8, c: i32, n: usize) -> *mut u8 {
    unsafe {
        let mut i = 0usize;
        while i < n {
            core::ptr::write_volatile(dst.add(i), c as u8);
            i += 1;
        }
        dst
    }
}

#[no_mangle]
pub extern "C" fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    unsafe {
        let mut i = 0usize;
        while i < n {
            let x = core::ptr::read_volatile(a.add(i));
            let y = core::ptr::read_volatile(b.add(i));
            if x != y {
                return x as i32 - y as i32;
            }
            i += 1;
        }
        0
    }
}
