// osiris-kernel/src/procs.rs
// ============================================================
// procs.rs - таблица процессов ядра (этапы 18a/18б).
//
// 18a: PCB x8 - монотонный PID, состояние, имя, аргументы, код
// выхода; cmd_run ведёт ОДИН процесс (spawn -> launch -> finish).
//
// 18б: кооперативная многозадачность. PCB получает СОХРАНЁННЫЙ
// КОНТЕКСТ (22 qwords = образ Frame: 15 GPR + vector/err +
// iret-хвост rip/cs/rflags/rsp/ss), CR3 (собственная таблица
// страниц процесса, PD[1] -> 2MiB-фрейм с 0x400000) и ЛИЧНУЮ
// строку аргументов (слот 14 больше не глобальный: каждый процесс
// читает свои аргументы из своего PCB). Новое состояние Ready:
// процесс создан синтетическим контекстом (ещё не стартовал) или
// уступил CPU через yield (слот 16) и ждёт планировщика.
// Планировщик round-robin: pick_next ищет Ready по кругу после
// текущего слота. 18б: переключения добровольные (yield); 18в:
// добавлено ВЫТЕСНЕНИЕ - таймер (IRQ0) из ring 3 сохраняет
// контекст и передаёт CPU Ready-соседу. Все операции - чистые
// функции над статиками: логика покрыта host-тестами
// (host_test_18b.rs), фреймы/CR3 - boot-тестами.
//
// Нули .bss - корректное состояние (asm_start обнуляет .bss):
// PState::Free = 0, CURRENT_PID = 0 (PID 0 не выдаётся - "процесса
// нет"), NEXT_PID = 0 (первый spawn выдаст 1). Отдельной
// инициализации модуль не требует.
// ============================================================

/// Слотов в таблице. 8 - по числу пользовательских 2MiB-фреймов
/// 0x400000..0x2000000 (RAM 30 МБ). Истории (Exited/Failed) остаются
/// в таблице до переиспользования слота - ps показывает их как
/// журнал запусков.
pub const MAX_PROC: usize = 8;

/// Предел имени в PCB - как в ОФС (47 байт UTF-8).
pub const NAME_CAP: usize = 47;

/// Образ контекста = Frame из user.rs (22 qwords, порядок полей
/// тот же: r15..rax, vector, err, rip, cs, rflags, rsp, ss).
/// procs.rs про Frame не знает - копирование целиком.
pub const CTX_WORDS: usize = 22;

/// Предел строки аргументов процесса (слот 14) - как CAP_ARGS в user.rs.
pub const ARGS_CAP: usize = 128;

#[derive(Clone, Copy, PartialEq)]
pub enum PState {
    /// Слот пуст (нуль .bss).
    Free = 0,
    /// Исполняется сейчас (CURRENT_PID указывает на него).
    Run = 1,
    /// Готов, ждёт планировщика: создан синтетическим контекстом
    /// или уступил CPU через yield (слот 16).
    Ready = 2,
    /// Завершилась сама (слот 13), код в exit_code.
    Exited = 3,
    /// Упала (исключение) или убита ядром; exit_code = вектор/слот.
    Failed = 4,
}

#[derive(Clone, Copy)]
pub struct Proc {
    pub pid: u32,
    pub state: PState,
    /// Имя файла ОФС как есть (UTF-8) - ps печатает kputs_utf8.
    pub name: [u8; 48],
    pub name_len: usize,
    /// Длина строки аргументов процесса (слот 14), 0 - без аргументов.
    pub args_len: usize,
    /// Личная строка аргументов: слот 14 обслуживает ТЕКУЩИЙ процесс
    /// из его PCB, а не из глобального буфера (18б: у каждого свои).
    pub args: [u8; ARGS_CAP],
    /// Exited: код выхода; Failed: вектор исключения или слот kill.
    pub exit_code: u32,
    /// Сохранённый контекст (образ Frame) - заполняется при yield и
    /// при создании синтетического контекста (старт Ready-процесса).
    pub ctx: [u64; CTX_WORDS],
    /// CR3 собственной таблицы страниц процесса (18б); 0 - нет.
    pub cr3: u64,
    /// Физический 2MiB-фрейм пользователя (VMA 0x200000 -> frame); 0 - нет.
    pub frame: u64,
}

static mut TABLE: [Proc; MAX_PROC] = [Proc {
    pid: 0,
    state: PState::Free,
    name: [0; 48],
    name_len: 0,
    args_len: 0,
    args: [0; ARGS_CAP],
    exit_code: 0,
    ctx: [0; CTX_WORDS],
    cr3: 0,
    frame: 0,
}; MAX_PROC];

/// Последний выданный PID (монотонный, не переиспользуется).
static mut NEXT_PID: u32 = 0;

/// PID исполняющегося процесса; 0 - сейчас программа не запущена.
/// Слот 15 ABI (S_GET_PID) отдаёт именно его.
static mut CURRENT_PID: u32 = 0;

/// Полный сброс (host-тесты; ядро стартует с нулевым .bss и без него
/// обойдётся, но тестам нужен чистый лист между группами проверок).
pub fn reset_all() {
    unsafe {
        for i in 0..MAX_PROC {
            let p = &mut TABLE[i];
            p.pid = 0;
            p.state = PState::Free;
            p.name = [0; 48];
            p.name_len = 0;
            p.args_len = 0;
            p.args = [0; ARGS_CAP];
            p.exit_code = 0;
            p.ctx = [0; CTX_WORDS];
            p.cr3 = 0;
            p.frame = 0;
        }
        NEXT_PID = 0;
        CURRENT_PID = 0;
    }
}

/// Регистрирует процесс и делает его текущим (состояние Run).
/// Возвращает PID; 0 = отказ (все 8 слотов живые; в 18a/18б не
/// случается - но контракт оставлен для 18в). Свободных слотов нет -
/// переиспользуем старейший завершённый (первый не-Run/не-Ready),
/// историю затираем.
pub fn spawn(name: &[u8], args_len: usize) -> u32 {
    unsafe {
        let mut slot: Option<usize> = None;
        for i in 0..MAX_PROC {
            if TABLE[i].state == PState::Free {
                slot = Some(i);
                break;
            }
        }
        if slot.is_none() {
            for i in 0..MAX_PROC {
                if TABLE[i].state != PState::Run && TABLE[i].state != PState::Ready {
                    slot = Some(i);
                    break;
                }
            }
        }
        let i = match slot {
            Some(i) => i,
            None => return 0,
        };
        NEXT_PID += 1;
        let p = &mut TABLE[i];
        p.pid = NEXT_PID;
        p.state = PState::Run;
        let n = name.len().min(NAME_CAP).min(p.name.len());
        p.name[..n].copy_from_slice(&name[..n]);
        p.name_len = n;
        // длина аргументов от вызывающего (совместимость 18a);
        // set_args_current/set_args_at перезапишут вместе со строкой
        p.args_len = args_len.min(ARGS_CAP);
        p.args = [0; ARGS_CAP];
        p.exit_code = 0;
        p.ctx = [0; CTX_WORDS];
        p.cr3 = 0;
        p.frame = 0;
        // длина аргументов ставится set_args_current (по CURRENT_PID,
        // который spawn уже установил); параметр - для совместимости 18a
        let _ = args_len;
        CURRENT_PID = NEXT_PID;
        NEXT_PID
    }
}

/// Завершение: ok=true -> Exited (exit_code = код выхода), false ->
/// Failed (exit_code = вектор исключения или слот kill). false в
/// ответе = живого (Run) процесса с таким PID нет (двойной finish).
pub fn finish(pid: u32, ok: bool, exit_code: u32) -> bool {
    unsafe {
        for i in 0..MAX_PROC {
            if TABLE[i].pid == pid && TABLE[i].state == PState::Run {
                TABLE[i].state = if ok { PState::Exited } else { PState::Failed };
                TABLE[i].exit_code = exit_code;
                if CURRENT_PID == pid {
                    CURRENT_PID = 0;
                }
                return true;
            }
        }
        false
    }
}

/// Слот текущего процесса (Run и CURRENT_PID совпадают).
pub fn current_slot() -> Option<usize> {
    unsafe {
        if CURRENT_PID == 0 {
            return None;
        }
        for i in 0..MAX_PROC {
            if TABLE[i].pid == CURRENT_PID && TABLE[i].state == PState::Run {
                return Some(i);
            }
        }
        None
    }
}

/// Завершить ТЕКУЩИЙ процесс (путь exit/kill из слота ABI).
/// ok=true -> Exited(code), false -> Failed(code). false в ответе -
/// текущего нет (двойной выход - ошибка вызова).
pub fn finish_current(ok: bool, code: u32) -> bool {
    match current_slot() {
        Some(i) => {
            let pid = pid_at(i);
            finish(pid, ok, code)
        }
        None => false,
    }
}

/// Планировщик round-robin: первый Ready по кругу ПОСЛЕ слота
/// `after` (потом с начала таблицы). None - Ready нет.
pub fn pick_next(after: usize) -> Option<usize> {
    unsafe {
        for k in 1..=MAX_PROC {
            let i = (after + k) % MAX_PROC;
            if TABLE[i].state == PState::Ready {
                return Some(i);
            }
        }
        None
    }
}

/// Переключение: текущий (Run) -> Ready, next (Ready) -> Run,
/// CURRENT_PID = pid(next). Вызывается ПОСЛЕ сохранения контекста
/// текущего и ПЕРЕД загрузкой контекста next (yield/exit/fault).
pub fn switch_to(cur_slot: usize, next_slot: usize) -> u32 {
    unsafe {
        TABLE[cur_slot].state = PState::Ready;
        TABLE[next_slot].state = PState::Run;
        CURRENT_PID = TABLE[next_slot].pid;
        CURRENT_PID
    }
}

/// Принять Ready-процесс в Run БЕЗ трогания текущего слота (текущий
/// уже завершён finish'ем). Ready -> Run, CURRENT_PID = pid(next).
pub fn adopt_next(next_slot: usize) -> u32 {
    unsafe {
        TABLE[next_slot].state = PState::Run;
        CURRENT_PID = TABLE[next_slot].pid;
        CURRENT_PID
    }
}

/// Слот процесса по PID (для launch_multi после пары spawn).
pub fn slot_by_pid(pid: u32) -> Option<usize> {
    unsafe {
        for i in 0..MAX_PROC {
            if TABLE[i].pid == pid {
                return Some(i);
            }
        }
        None
    }
}

/// Личные аргументы ПРОИЗВОЛЬНОГО слота (launch_multi ставит их
/// обоим процессам до запуска; set_args_current - только текущему).
pub fn set_args_at(i: usize, args: &[u8]) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        let n = args.len().min(ARGS_CAP);
        TABLE[i].args[..n].copy_from_slice(&args[..n]);
        TABLE[i].args_len = n;
        true
    }
}

/// Явно поставить состояние (синтетический старт: spawn дал Run,
/// второй процесс должен стать Ready до запуска первого).
pub fn set_state(i: usize, st: PState) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        TABLE[i].state = st;
        true
    }
}

/// CURRENT_PID = pid слота (launch_multi: CURRENT - стартующий P1).
pub fn make_current(i: usize) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        CURRENT_PID = TABLE[i].pid;
        true
    }
}

/// Текущий PID (0 - программы не запущены). Читается слотом 15.
pub fn current_pid() -> u32 {
    unsafe { CURRENT_PID }
}

pub fn state_at(i: usize) -> PState {
    if i >= MAX_PROC {
        return PState::Free;
    }
    unsafe { TABLE[i].state }
}

pub fn pid_at(i: usize) -> u32 {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe { TABLE[i].pid }
}

pub fn exit_code_at(i: usize) -> u32 {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe { TABLE[i].exit_code }
}

/// Копия имени в out (UTF-8 как записали). Возвращает длину.
pub fn name_at(i: usize, out: &mut [u8]) -> usize {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe {
        let n = TABLE[i].name_len.min(out.len());
        out[..n].copy_from_slice(&TABLE[i].name[..n]);
        n
    }
}

pub fn args_len_at(i: usize) -> usize {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe { TABLE[i].args_len }
}

// ---------- 18б: контекст, CR3, личные аргументы ----------

/// Сохранить контекст (образ Frame, 22 qwords) в слот.
pub fn set_ctx(i: usize, ctx: &[u64; CTX_WORDS]) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        TABLE[i].ctx = *ctx;
        true
    }
}

/// Загрузить контекст слота в out (для записи в фрейм прерывания).
pub fn ctx_copy(i: usize, out: &mut [u64; CTX_WORDS]) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        *out = TABLE[i].ctx;
        true
    }
}

pub fn set_cr3(i: usize, cr3: u64) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        TABLE[i].cr3 = cr3;
        true
    }
}

pub fn cr3_at(i: usize) -> u64 {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe { TABLE[i].cr3 }
}

pub fn set_frame(i: usize, frame: u64) -> bool {
    if i >= MAX_PROC {
        return false;
    }
    unsafe {
        TABLE[i].frame = frame;
        true
    }
}

pub fn frame_at(i: usize) -> u64 {
    if i >= MAX_PROC {
        return 0;
    }
    unsafe { TABLE[i].frame }
}

/// Личные аргументы процесса: записать в слот ТЕКУЩЕГО процесса
/// (вызывается после spawn - CURRENT_PID уже установлен).
/// Возвращает false, если текущего нет.
pub fn set_args_current(args: &[u8]) -> bool {
    match current_slot() {
        Some(i) => {
            unsafe {
                let n = args.len().min(ARGS_CAP);
                TABLE[i].args[..n].copy_from_slice(&args[..n]);
                TABLE[i].args_len = n;
            }
            true
        }
        None => false,
    }
}

/// Личные аргументы ТЕКУЩЕГО процесса: копия в buf (слот 14).
/// Возвращает длину; 0 - процесса нет или аргументов нет.
pub fn args_copy_current(buf: *mut u8, max: usize) -> usize {
    match current_slot() {
        Some(i) => unsafe {
            let n = TABLE[i].args_len.min(max);
            core::ptr::copy_nonoverlapping(TABLE[i].args.as_ptr(), buf, n);
            n
        },
        None => 0,
    }
}

/// Занятых слотов (не Free) - для ps и тестов.
pub fn used_slots() -> usize {
    unsafe {
        let mut n = 0;
        for i in 0..MAX_PROC {
            if TABLE[i].state != PState::Free {
                n += 1;
            }
        }
        n
    }
}
