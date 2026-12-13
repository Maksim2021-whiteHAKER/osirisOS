// osiris-kernel/src/user.rs
// ============================================================
// user.rs - ring 3 + ABI v3, этап 17a.
// Первая настоящая защита ядра: пользовательские программы
// исполняются в КОЛЬЦЕ 3 и общаются с ядром через гейт INT 0x30.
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

/// Загрузка программы (PD[1] страниц stage2: 0x200000-0x400000, U/S).
pub const PROG_ADDR: u64 = 0x20_0000;
/// Предел размера программы (стек юзера выше 0x300000).
pub const PROG_MAX: u64 = 0x10_0000;
/// Верх пользовательского стека.
pub const USER_STACK_TOP: u64 = 0x3F_0000;
/// Диапазон валидных указателей ring 3 (вся PD[1]).
pub const USER_LO: u64 = 0x20_0000;
pub const USER_HI: u64 = 0x40_0000;

/// Стек syscall/fault (rsp0 в TSS) - в supervisor-странице 0:
/// над кучей (0x50000..0x60000), под стеком ядра 0x90000.
pub const RSP0_TOP: u64 = 0x8_0000;
/// Стек double fault (IST1).
pub const IST1_TOP: u64 = 0x7_B000;

/// Куча начинается в 0x50000 (allocator.rs) - всё, что ядро
/// кладёт в .bss ниже ядра, обязано кончиться до неё.
pub const HEAP_ADDR: u64 = 0x5_0000;

pub const ABI_VERSION: u64 = 5;

// ---------- слоты ABI v5 (v4 + PID процесса, 18a) ----------

pub const S_PRINT_STRING: u64 = 0; // (RBX=ptr CP866)
pub const S_PRINT_UTF8: u64 = 1; // (RBX=ptr UTF-8)
pub const S_PRINT_UINT: u64 = 2; // (RBX=n)
pub const S_PRINT_INT: u64 = 3; // (RBX=n)
pub const S_PRINT_HEX: u64 = 4; // (RBX=n)
pub const S_OFS_READ: u64 = 5; // (RBX=name, RCX=buf, RDX=max) -> size/-1/-2/-3
pub const S_OFS_WRITE: u64 = 6; // (RBX=name, RCX=text) -> size/-1
pub const S_OFS_DELETE: u64 = 7; // (RBX=name) -> size/-1
pub const S_OFS_FREE: u64 = 8; // () -> свободных блоков
pub const S_UPTIME: u64 = 9; // () -> 0 (таймера в ядре нет)
pub const S_READ_KEY: u64 = 10; // () -> контракт kbd_read_key
pub const S_SET_CURSOR: u64 = 11; // (RBX=pos 0..1999) - но не выше стартовой позиции программы
pub const S_CLEAR: u64 = 12; // ()
pub const S_EXIT: u64 = 13; // (RBX=код) - управление программе не вернётся
pub const S_GET_ARGS: u64 = 14; // (RBX=buf, RCX=max) -> сколько байт скопировано / -1
pub const S_GET_PID: u64 = 15; // () -> PID процесса (18a); 0 = процесса нет

/// Вектор syscall-гейта.
pub const VEC_SYSCALL: u64 = 0x30;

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
/// table[0..31] - исключения, table[32] - generic, table[33] - syscall.
/// У вектора 8 (DF) - IST1, у 0x30 - DPL3.
pub fn fill_idt(table: &[usize; 34]) {
    unsafe {
        for i in 0..IDT_LEN {
            let (handler, flags, ist) = if (i as u64) == VEC_SYSCALL {
                (table[33], 0xEEu8, 0u8) // P=1, DPL=3, interrupt gate
            } else if i < 32 {
                (table[i], 0x8Eu8, if i == 8 { 1 } else { 0 })
            } else {
                (table[32], 0x8Eu8, 0)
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
static mut ARGS: [u8; CAP_ARGS] = [0; CAP_ARGS];
static mut ARGS_LEN: usize = 0;

/// Задать аргументы следующего запуска (main.rs перед user::launch).
pub fn set_launch_args(a: &[u8]) {
    unsafe {
        let n = a.len().min(CAP_ARGS);
        ARGS[..n].copy_from_slice(&a[..n]);
        ARGS_LEN = n;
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
/// вернётся 0. Сама строка лежит в ЯДРЕ (ARGS), поэтому валидируется
/// только буфер юзера - как в ofs_read. pub - host-тест 17d.
/// Валидация ВЕСЬ диапазона buf..buf+max (не только первого байта):
/// буфер у самой границы 0x3FFFFF не должен дать копирование за
/// USER_HI в область ядра.
pub unsafe fn slot_get_args(buf: u64, max: u64) -> i64 {
    if max == 0 || !user_range_ok(buf, max) {
        return -1;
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
            None => kill(fr, S_PRINT_STRING, a),
        },
        S_PRINT_UTF8 => match user_cstr(a, CAP_PRINT) {
            Some(s) => (scr().out_utf8)(&s),
            None => kill(fr, S_PRINT_UTF8, a),
        },
        S_PRINT_UINT => (scr().out_uint)(a),
        S_PRINT_INT => (scr().out_int)(a as i64),
        S_PRINT_HEX => (scr().out_hex)(a),
        S_OFS_READ => return slot_ofs_read(a, b, c) as u64,
        S_OFS_WRITE => return slot_ofs_write(a, b) as u64,
        S_OFS_DELETE => return slot_ofs_delete(a) as u64,
        S_OFS_FREE => return (ofs::super_total_blocks() - ofs::bitmap_used()) as u64,
        S_UPTIME => return 0, // таймера в ядре нет (IF=0, polling)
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
        S_EXIT => {
            // выход: назад в ring 3 не возвращаемся
            R_EXITED = true;
            R_KILLED = false;
            R_CODE = a;
            leave_task();
        }
        _ => return (-1i64) as u64, // неизвестный слот
    }
    0
}

/// Плохой указатель/строка в слоте: программа убита, управление
/// программе не возвращается.
unsafe fn kill(fr: &Frame, slot: u64, addr: u64) -> ! {
    R_EXITED = false;
    R_KILLED = true;
    R_SLOT = slot;
    R_ADDR = addr;
    R_VECTOR = fr.vector;
    R_RIP = fr.rip;
    leave_task();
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

/// Запускает байты программы в ring 3 (на PROG_ADDR). Хвост первого
/// сектора после программы - нулями: байт 0x00 у x86 = add [rax], al
/// при RAX=0, а 0 - supervisor-страница -> гарантированный PF,
/// если исполнение ушло за конец программы.
pub unsafe fn launch(bytes: &[u8]) -> LaunchResult {
    if bytes.is_empty() || bytes.len() as u64 > PROG_MAX {
        return LaunchResult::NotLoaded("razmer");
    }
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), PROG_ADDR as *mut u8, bytes.len());
        // нулевой хвост до границы сектора (стоп-пад для runaway-кода)
        let tail = PROG_ADDR + bytes.len() as u64;
        let sector_end = (PROG_ADDR + 512) & !511;
        if tail < sector_end {
            core::ptr::write_bytes(tail as *mut u8, 0, (sector_end - tail) as usize);
        }
        // сброс статусов предыдущего запуска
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
        enter_user(PROG_ADDR, USER_STACK_TOP, ABI_VERSION);
        collect_result()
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
.global vec_unknown, vec_syscall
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
    mov qword ptr [rsp+16], 0x02 // rflags: IF=0 (прерываний нет)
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
        fn vec_unknown();
        fn vec_syscall();
        pub fn enter_user(rip: u64, rsp: u64, version: u64);
        pub fn return_to_kernel();
        pub fn load_gdt_asm();
        pub fn load_idt_asm();
    }

    /// Таблица хендлеров для fill_idt (адреса stub'ов; строится в
    /// рантайме - cast fn->usize в const eval запрещён):
    /// 0..31 - исключения, 32 - generic, 33 - syscall.
    pub fn vec_table() -> [usize; 34] {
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
            fa(vec_unknown),
            fa(vec_syscall),
        ]
    }
}

#[cfg(target_os = "linux")]
mod lowlevel {
    /// Host: таблица заглушек (fill_idt/tables_sane тестируются чисто).
    pub fn vec_table() -> [usize; 34] {
        [0; 34]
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
        if fr.cs & 3 != 0 {
            // падение ring 3: убить программу, вернуться в ядро
            R_EXITED = false;
            R_KILLED = false;
            R_VECTOR = fr.vector;
            R_ERR = fr.err;
            R_RIP = fr.rip;
            R_SLOT = 0;
            R_ADDR = 0;
            leave_task();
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
