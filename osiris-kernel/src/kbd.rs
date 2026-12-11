// ============================================================
// kbd.rs - клавиатура PS/2, polling (без IDT), этап 16c.
// Порт драйвера этапа 14 (x86_64/core/keyboard.c, IRQ-версия) 1-в-1:
//
//   - скан-коды Set 1; старший бит = отпускание (учитываются
//     только модификаторы: Shift 0x2A/0x36, Ctrl 0x1D, Alt 0x38)
//   - спецклавиши: Backspace 0x0E, Enter 0x1C, Esc 0x01, Tab 0x0F,
//     CapsLock 0x3A, NumLock 0x45, Home 0x47, Up 0x48, Left 0x4B,
//     Right 0x4D, End 0x4F, Down 0x50, Insert 0x52, Delete 0x53
//   - CapsLock ПЕРЕКЛЮЧАЕТ РУС/ЛАТ (не регистр!) - конвенция этапа 14
//   - префикс 0xE0 не отслеживается (как в этапе 14): байт 0xE0
//     уходит в таблицы и даёт 0, следующий код обрабатывается сам -
//     нампад и выделенные стрелки работают одинаково
//   - раскладка ЙЦУКЕН в CP866 (совпадает со шрифтом VGA):
//     А-Я 0x80-0x9F, а-п 0xA0-0xAF, р-я 0xE0-0xEF, Ё/ё 0xF0/0xF1,
//     № 0xFC; таблицы перенесены из keyboard.c с сохранением позиций
//
// Контракт kbd_read_key (ABI слот 10 этапа 14):
//   0 - клавиши нет, >0 - символ CP866, <0 - спецклавиша KEY_*.
//   Константы KEY_* - точная копия osapi.h этапа 14.
//
// В ядре - опрос: статус 0x64 (бит 0 = выходной буфер полон),
// скан-код 0x60. IDT нет, IF=0 - прерываний не будет.
// В host-тесте порты подменяются хуком host_in8 (как в ata.rs).
// ============================================================

// --- контракт клавиш (osapi.h этапа 14, номера не менять!) ---

pub const KEY_BACKSPACE: i32 = -1;
pub const KEY_ENTER: i32 = -2;
pub const KEY_ESC: i32 = -3;
pub const KEY_TAB: i32 = -4;
pub const KEY_CAPS_LOCK: i32 = -5;
pub const KEY_NUM_LOCK: i32 = -6;
pub const KEY_UP: i32 = -7;
pub const KEY_DOWN: i32 = -8;
pub const KEY_RIGHT: i32 = -9;
pub const KEY_LEFT: i32 = -10;
pub const KEY_DELETE: i32 = -11;
pub const KEY_INSERT: i32 = -12;
pub const KEY_HOME: i32 = -13;
pub const KEY_END: i32 = -14;

const MOD_SHIFT: u8 = 1;
const MOD_CTRL: u8 = 2;
const MOD_ALT: u8 = 4;

// --- состояние (порт этапа 14) ---

static mut MODS: u8 = 0;
static mut RUS: bool = false; // в этапе 14 ruskbd = 0: старт по-английски

/// Текущая раскладка (для статусной строки редактора).
pub fn is_rus() -> bool {
    unsafe { RUS }
}

/// Смена раскладки извне (тесты, статус).
pub fn set_rus(v: bool) {
    unsafe { RUS = v };
}

// --- раскладки: индекс = set-1 сканкод, байт-в-байт из keyboard.c ---
// (пробел в C-таблицах стоял на мёртвой позиции 0x37 - он всегда
// обрабатывается switch'ом раньше таблиц, поэтому здесь на 0x39)

static RU_NORM: [u8; 64] = [
    0x00, 0x00, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30, 0x2D, 0x3D, 0x00, 0x00, // 0x00-0x0F
    0xA9, 0xE6, 0xE3, 0xAA, 0xA5, 0xAD, 0xA3, 0xE8, 0xE9, 0xA7, 0xE5, 0xEA, 0x00, 0x00, 0xE4, 0xEB, // 0x10-0x1F
    0xA2, 0xA0, 0xAF, 0xE0, 0xAE, 0xAB, 0xA4, 0xA6, 0xED, 0xF1, 0x00, 0x5C, 0xEF, 0xE7, 0xE1, 0xAC, // 0x20-0x2F
    0xA8, 0xE2, 0xEC, 0xA1, 0xEE, 0x2E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x30-0x3F
];
static RU_SHIFT: [u8; 64] = [
    0x00, 0x00, 0x21, 0x22, 0xFC, 0x3B, 0x25, 0x3A, 0x3F, 0x2A, 0x28, 0x29, 0x5F, 0x2B, 0x00, 0x00, // 0x00-0x0F
    0x89, 0x96, 0x93, 0x8A, 0x85, 0x8D, 0x83, 0x98, 0x99, 0x87, 0x95, 0x9A, 0x00, 0x00, 0x94, 0x9B, // 0x10-0x1F
    0x82, 0x80, 0x8F, 0x90, 0x8E, 0x8B, 0x84, 0x86, 0x9D, 0xF0, 0x00, 0x5C, 0x9F, 0x97, 0x91, 0x8C, // 0x20-0x2F
    0x88, 0x92, 0x9C, 0x81, 0x9E, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x30-0x3F
];
static US_NORM: [u8; 64] = [
    // 0x00-0x0F
    0x00, 0x00, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0', b'-', b'=', 0x00, 0x00,
    // 0x10-0x1F: q..p, [ ] на 0x1A/0x1B; 0x1C/0x1D = Enter/Ctrl (switch)
    b'q', b'w', b'e', b'r', b't', b'y', b'u', b'i', b'o', b'p', b'[', b']', 0x00, 0x00, b'a', b's',
    // 0x20-0x2F: 0x2A = Shift (switch); ` 0x29, \ 0x2B
    b'd', b'f', b'g', b'h', b'j', b'k', b'l', b';', b'\'', b'`', 0x00, b'\\', b'z', b'x', b'c', b'v',
    // 0x30-0x3F: b n m , . / ; пробел 0x39 (в C лежал на мёртвой 0x37)
    b'b', b'n', b'm', b',', b'.', b'/', 0x00, 0x00, 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
static US_SHIFT: [u8; 64] = [
    // 0x00-0x0F
    0x00, 0x00, b'!', b'@', b'#', b'$', b'%', b'^', b'&', b'*', b'(', b')', b'_', b'+', 0x00, 0x00,
    // 0x10-0x1F
    b'Q', b'W', b'E', b'R', b'T', b'Y', b'U', b'I', b'O', b'P', b'{', b'}', 0x00, 0x00, b'A', b'S',
    // 0x20-0x2F
    b'D', b'F', b'G', b'H', b'J', b'K', b'L', b':', b'"', b'~', 0x00, b'|', b'Z', b'X', b'C', b'V',
    // 0x30-0x3F
    b'B', b'N', b'M', b'<', b'>', b'?', 0x00, 0x00, 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

// --- декодирование ---

/// Скан-код -> клавиша по контракту этапа 14 (0 / символ / KEY_*).
/// Модификаторы и раскладка живут в статиках модуля.
pub fn scancode_to_char(sc: u8) -> i32 {
    unsafe {
        // отпускание: обновляем модификаторы, символа нет
        if sc & 0x80 != 0 {
            let make = sc & 0x7F;
            if make == 0x2A || make == 0x36 {
                MODS &= !MOD_SHIFT;
            }
            if make == 0x1D {
                MODS &= !MOD_CTRL;
            }
            if make == 0x38 {
                MODS &= !MOD_ALT;
            }
            return 0;
        }
        match sc {
            0x2A | 0x36 => {
                MODS |= MOD_SHIFT;
                return 0;
            }
            0x1D => {
                MODS |= MOD_CTRL;
                return 0;
            }
            0x38 => {
                MODS |= MOD_ALT;
                return 0;
            }
            0x0E => return KEY_BACKSPACE,
            0x1C => return KEY_ENTER,
            0x01 => return KEY_ESC,
            0x0F => return KEY_TAB,
            0x3A => {
                RUS = !RUS; // CapsLock = РУС/ЛАТ (этап 14)
                return KEY_CAPS_LOCK;
            }
            0x45 => return KEY_NUM_LOCK,
            0x47 => return KEY_HOME,
            0x4F => return KEY_END,
            0x48 => return KEY_UP,
            0x4B => return KEY_LEFT,
            0x4D => return KEY_RIGHT,
            0x50 => return KEY_DOWN,
            0x52 => return KEY_INSERT,
            0x53 => return KEY_DELETE,
            0x39 => return b' ' as i32,
            _ => {}
        }
        // 17b-фикс: раньше ЛЮБОЙ байт вне switch (0xE0-префикс
        // стрелок/Ins/Del, F6-F12 = 0x40-0x58, нампад +, Pause...)
        // проваливался в таблицы индексом: таблицы [u8; 64], а байт
        // 0xE0 = 224 -> выход за границу -> PANIC -> KERNEL PANIC! в
        // (0,0) и заморозка ядра без единого эха клавиши. Теперь
        // неизвестный/префиксный байт - просто "нет клавиши": 0xE0
        // даёт 0, следующий байт обрабатывается сам (стрелки и
        // прочие E0-дубли работают через switch выше), как в этапе 14.
        if sc >= 0x40 {
            return 0;
        }
        let ch = if RUS {
            if MODS & MOD_SHIFT != 0 { RU_SHIFT[sc as usize] } else { RU_NORM[sc as usize] }
        } else {
            if MODS & MOD_SHIFT != 0 { US_SHIFT[sc as usize] } else { US_NORM[sc as usize] }
        };
        if ch == 0 { 0 } else { ch as i32 }
    }
}

// --- порты (в ядре - настоящие, в host-тесте - хук) ---

#[cfg(not(target_os = "linux"))]
unsafe fn kbd_in8(port: u16) -> u8 {
    let v: u8;
    unsafe {
        core::arch::asm!(
            "in al, dx",
            out("al") v,
            in("dx") port,
            options(nomem, nostack, preserves_flags)
        );
    }
    v
}

#[cfg(target_os = "linux")]
unsafe fn kbd_in8(port: u16) -> u8 {
    extern "C" {
        fn host_in8(port: u16) -> u8;
    }
    unsafe { host_in8(port) }
}

/// Неблокирующее чтение клавиши (порт этапа 14):
/// 0 = буфер контроллера пуст, иначе scancode_to_char.
pub fn kbd_read_key() -> i32 {
    unsafe {
        // бит 0 статуса 0x64 = выходной буфер полон
        if kbd_in8(0x64) & 1 == 0 {
            return 0;
        }
        let sc = kbd_in8(0x60);
        scancode_to_char(sc)
    }
}
