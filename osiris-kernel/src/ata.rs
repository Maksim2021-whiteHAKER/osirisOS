// ============================================================
// ata.rs - драйвер диска ATA-PIO, этап 16a
// Первичный канал (порты 0x1F0-0x1F7 + 0x3F6), мастер-диск,
// LBA28, чтение в режиме polling.
//
// Почему polling: прерывания выключены ещё с этапа 15b (IF=0,
// IDT в ядре нет), поэтому драйвер ждёт флаги статуса сам.
// Каждое ожидание ограничено счётчиком: ошибка или отсутствие
// диска не может завесить ядро - вернётся false.
//
// API:
//   ata_identify() -> bool   - диск отвечает? заполняет буфер
//                              идентификации (читать через ident_word)
//   ident_word(i) -> u16     - слово i идентификации
//                              (60/61 = число LBA-секторов, LBA28;
//                               слова 57/58 - ёмкость в CHS-геометрии,
//                               у QEMU они НЕ равны числу секторов образа)
//   ata_read_sectors(lba, count, buf) -> bool
//                            - PIO-чтение count (1..=255) секторов
//                              в buf (нужно count*512 байт)
//   ata_write_sectors(lba, count, buf) -> bool
//                            - PIO-запись count (1..=255) секторов
//                              из buf (этап 16d): зеркало чтения -
//                              команда 0x30 вместо 0x20, outsw
//                              вместо insw; после последних данных
//                              устройство ещё BSY (пишет на носитель),
//                              дожидаемся сброса перед выходом
//
// Доступ к портам под cfg: НЕ-linux (ядро) - настоящие in/out;
// linux (host-тест) - хуки host_*, за которыми фейковый контроллер.
// ============================================================

// --- доступ к портам ввода-вывода ---

#[cfg(not(target_os = "linux"))]
mod ports {
    use core::arch::asm;

    #[inline(always)]
    pub unsafe fn in8(port: u16) -> u8 {
        let v: u8;
        unsafe {
            asm!("in al, dx", in("dx") port, lateout("al") v, options(nomem, nostack));
        }
        v
    }

    #[inline(always)]
    pub unsafe fn out8(port: u16, v: u8) {
        unsafe {
            asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack));
        }
    }

    /// Читает words 16-битных слов из порта в buf (пишет через ES:RDI;
    /// в long mode база ES = 0, так что это честный указатель).
    #[inline(always)]
    pub unsafe fn insw(port: u16, buf: *mut u16, words: usize) {
        unsafe {
            asm!(
                "cld",
                "rep insw",
                in("dx") port,
                in("ecx") words,
                inout("rdi") buf as usize => _,
                lateout("rcx") _,
                options(nostack)
            );
        }
    }
    /// Пишет words 16-битных слов из buf в порт (читает через DS:RSI;
    /// в long mode база DS = 0, так что это честный указатель).
    #[inline(always)]
    pub unsafe fn outsw(port: u16, buf: *const u16, words: usize) {
        unsafe {
            asm!(
                "cld",
                "rep outsw",
                in("dx") port,
                in("ecx") words,
                inout("rsi") buf as usize => _,
                lateout("rcx") _,
                options(nostack)
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod ports {
    // хост-тест: доступ к фейковому контроллеру
    extern "C" {
        pub fn host_in8(port: u16) -> u8;
        pub fn host_out8(port: u16, v: u8);
        pub fn host_insw(port: u16, buf: *mut u16, words: usize);
        pub fn host_outsw(port: u16, buf: *const u16, words: usize);
    }

    #[inline(always)]
    pub unsafe fn in8(port: u16) -> u8 {
        unsafe { host_in8(port) }
    }

    #[inline(always)]
    pub unsafe fn out8(port: u16, v: u8) {
        unsafe { host_out8(port, v) }
    }

    #[inline(always)]
    pub unsafe fn insw(port: u16, buf: *mut u16, words: usize) {
        unsafe { host_insw(port, buf, words) }
    }

    #[inline(always)]
    pub unsafe fn outsw(port: u16, buf: *const u16, words: usize) {
        unsafe { host_outsw(port, buf, words) }
    }
}

// --- регистры первичного канала ---

const ATA_DATA: u16 = 0x1F0; // данные (insw)
const ATA_SECCOUNT: u16 = 0x1F2; // число секторов
const ATA_LBA0: u16 = 0x1F3; // LBA 0-7
const ATA_LBA1: u16 = 0x1F4; // LBA 8-15
const ATA_LBA2: u16 = 0x1F5; // LBA 16-23
const ATA_DRIVE: u16 = 0x1F6; // диск/голова + LBA 24-27
const ATA_STATUS: u16 = 0x1F7; // чтение: статус, запись: команда
const ATA_ALT: u16 = 0x3F6; // альтернативный статус (для паузы)

const CMD_READ: u8 = 0x20; // READ SECTORS
const CMD_WRITE: u8 = 0x30; // WRITE SECTORS (16d)
const CMD_IDENTIFY: u8 = 0xEC; // IDENTIFY DEVICE

const ST_BSY: u8 = 0x80;
const ST_DRQ: u8 = 0x08;
const ST_ERR: u8 = 0x01;

const TIMEOUT: usize = 1_000_000; // предел ожидания флага

// --- внутренние помощники ---

fn io_wait() {
    // ~400 нс: четыре чтения альтернативного статуса
    unsafe {
        ports::in8(ATA_ALT);
        ports::in8(ATA_ALT);
        ports::in8(ATA_ALT);
        ports::in8(ATA_ALT);
    }
}

/// Ждёт сброса BSY на регистре статуса. false = таймаут.
unsafe fn wait_not_bsy() -> bool {
    unsafe {
        let mut n = TIMEOUT;
        loop {
            let st = ports::in8(ATA_STATUS);
            if st & ST_BSY == 0 {
                return true;
            }
            n -= 1;
            if n == 0 {
                return false;
            }
        }
    }
}

// --- идентификация диска ---

static mut IDENT_BUF: [u16; 256] = [0; 256];

/// Выбор мастер-диска и IDENTIFY DEVICE.
/// true = диск ответил, данные в IDENT_BUF (читать через ident_word).
pub fn ata_identify() -> bool {
    unsafe {
        ports::out8(ATA_DRIVE, 0xA0); // мастер, LBA28
        io_wait();
        if !wait_not_bsy() {
            return false;
        }
        ports::out8(ATA_STATUS, CMD_IDENTIFY);
        let mut st = ports::in8(ATA_STATUS);
        if st == 0 {
            return false; // диска на этом порту нет
        }
        let mut n = TIMEOUT;
        while st & ST_BSY != 0 {
            st = ports::in8(ATA_STATUS);
            n -= 1;
            if n == 0 {
                return false;
            }
        }
        if st & ST_ERR != 0 || st & ST_DRQ == 0 {
            return false;
        }
        ports::insw(ATA_DATA, core::ptr::addr_of_mut!(IDENT_BUF) as *mut u16, 256);
        true
    }
}

/// Слово i из буфера идентификации (после успешного ata_identify).
pub fn ident_word(i: usize) -> u16 {
    unsafe { IDENT_BUF[i] }
}

// --- чтение секторов ---

/// PIO-чтение count (1..=255) секторов с LBA в buf (count*512 байт).
pub unsafe fn ata_read_sectors(lba: u32, count: u8, buf: *mut u8) -> bool {
    unsafe {
        if count == 0 || lba >= 1 << 28 {
            return false;
        }
        // выбрать диск и задать LBA
        ports::out8(ATA_DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
        io_wait();
        if !wait_not_bsy() {
            return false;
        }
        ports::out8(ATA_SECCOUNT, count);
        ports::out8(ATA_LBA0, (lba & 0xFF) as u8);
        ports::out8(ATA_LBA1, ((lba >> 8) & 0xFF) as u8);
        ports::out8(ATA_LBA2, ((lba >> 16) & 0xFF) as u8);
        ports::out8(ATA_DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
        io_wait();
        ports::out8(ATA_STATUS, CMD_READ);

        let mut p = buf as *mut u16;
        let mut left = count as usize;
        while left > 0 {
            // ждать готовности сектора (BSY=0 и DRQ=1)
            let mut n = TIMEOUT;
            let mut st;
            loop {
                st = ports::in8(ATA_STATUS);
                if st & ST_BSY == 0 {
                    break;
                }
                n -= 1;
                if n == 0 {
                    return false;
                }
            }
            if st & ST_ERR != 0 || st & ST_DRQ == 0 {
                return false;
            }
            ports::insw(ATA_DATA, p, 256);
            p = p.add(256);
            left -= 1;
            io_wait();
        }
        true
    }
}

// --- запись секторов (16d) ---

/// PIO-запись count (1..=255) секторов из buf на LBA (buf держит
/// count*512 байт). Зеркало чтения: та же выборка диска и LBA,
/// команда 0x30 вместо 0x20, outsw вместо insw. Отличия:
/// после передачи последних данных устройство уходит в BSY, пока
/// пишет сектор на носитель, - дожидаемся сброса, чтобы сразу за
/// записью можно было читать (сохранение ОФС читает метаданные
/// назад той же командой).
pub unsafe fn ata_write_sectors(lba: u32, count: u8, buf: *const u8) -> bool {
    unsafe {
        if count == 0 || lba >= 1 << 28 {
            return false;
        }
        // выбрать диск и задать LBA - как при чтении
        ports::out8(ATA_DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
        io_wait();
        if !wait_not_bsy() {
            return false;
        }
        ports::out8(ATA_SECCOUNT, count);
        ports::out8(ATA_LBA0, (lba & 0xFF) as u8);
        ports::out8(ATA_LBA1, ((lba >> 8) & 0xFF) as u8);
        ports::out8(ATA_LBA2, ((lba >> 16) & 0xFF) as u8);
        ports::out8(ATA_DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8);
        io_wait();
        ports::out8(ATA_STATUS, CMD_WRITE);

        let mut p = buf as *const u16;
        let mut left = count as usize;
        while left > 0 {
            // ждать готовности сектора (BSY=0 и DRQ=1)
            let mut n = TIMEOUT;
            let mut st;
            loop {
                st = ports::in8(ATA_STATUS);
                if st & ST_BSY == 0 {
                    break;
                }
                n -= 1;
                if n == 0 {
                    return false;
                }
            }
            if st & ST_ERR != 0 || st & ST_DRQ == 0 {
                return false;
            }
            ports::outsw(ATA_DATA, p, 256);
            p = p.add(256);
            left -= 1;
            io_wait();
        }
        // носитель: после последних данных устройство ещё BSY
        wait_not_bsy()
    }
}
