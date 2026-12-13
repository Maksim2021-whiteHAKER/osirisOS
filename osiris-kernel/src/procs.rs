// osiris-kernel/src/procs.rs
// ============================================================
// procs.rs - таблица процессов ядра (этап 18a).
//
// Пока (18a) процесс ОДИН: cmd_run запускает программу до конца,
// ядро всё это время ждёт выхода (IF=0, клавиатура - polling).
// Таблица - фундамент планировщика: монотонный PID, имя файла,
// длина аргументов, состояние и код выхода лежат в PCB уже
// сейчас - 18б добавит контекст и yield, 18в - вытесняющий
// планировщик по таймеру. Все операции - чистые функции над
// статиками, поэтому вся логика покрыта host-тестами
// (host_test_18a.rs).
//
// Нули .bss - корректное состояние (asm_start обнуляет .bss,
// 17d.1): PState::Free = 0, CURRENT_PID = 0 (PID 0 не выдаётся -
// "процесса нет"), NEXT_PID = 0 (первый spawn выдаст 1).
// Отдельной инициализации модуль не требует.
// ============================================================

/// Слотов в таблице. 8 - потолок на 18a/18б: живых процессов пока
/// один, но записи-истории (Exited/Failed) остаются в таблице до
/// переиспользования слота - ps показывает их как журнал запусков.
pub const MAX_PROC: usize = 8;

/// Предел имени в PCB - как в ОФС (47 байт UTF-8).
pub const NAME_CAP: usize = 47;

#[derive(Clone, Copy, PartialEq)]
pub enum PState {
    /// Слот пуст (нуль .bss).
    Free = 0,
    /// Исполняется сейчас.
    Run = 1,
    /// Завершилась сама (слот 13), код в exit_code.
    Exited = 2,
    /// Упала (исключение) или убита ядром; exit_code = вектор/слот.
    Failed = 3,
}

#[derive(Clone, Copy)]
pub struct Proc {
    pub pid: u32,
    pub state: PState,
    /// Имя файла ОФС как есть (UTF-8) - ps печатает kputs_utf8.
    pub name: [u8; 48],
    pub name_len: usize,
    /// Длина строки аргументов (слот 14), 0 - запускали без аргументов.
    pub args_len: usize,
    /// Exited: код выхода; Failed: вектор исключения или слот kill.
    pub exit_code: u32,
}

static mut TABLE: [Proc; MAX_PROC] = [Proc {
    pid: 0,
    state: PState::Free,
    name: [0; 48],
    name_len: 0,
    args_len: 0,
    exit_code: 0,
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
            p.exit_code = 0;
        }
        NEXT_PID = 0;
        CURRENT_PID = 0;
    }
}

/// Регистрирует процесс и делает его текущим. Возвращает PID;
/// 0 = отказ (все 8 слотов - живые Run; в 18a не случается - процесс
/// один за раз, а таблица понадобится планировщику 18в как есть).
/// Свободных слотов нет - переиспользуем старейший завершённый
/// (первый не-Run по порядку таблицы), историю затираем.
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
                if TABLE[i].state != PState::Run {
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
        p.args_len = args_len;
        p.exit_code = 0;
        CURRENT_PID = NEXT_PID;
        NEXT_PID
    }
}

/// Завершение: ok=true -> Exited (exit_code = код выхода), false ->
/// Failed (exit_code = вектор исключения или слот kill). false в
/// ответе = живого процесса с таким PID нет (двойной finish).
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
