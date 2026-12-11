// ============================================================
// editor.rs - редактор ОСИРИС в ядре, этап 16c.
// Порт логики edit.c (этап 14, ABI-программа) в ядро:
//
//   документ - байты CP866 с '\n'; '\r' допускается в файле
//   (CRLF оболочки) но невидим и не занимает колонку экрана
//   курсор на позиции '\n' = КОНЕЦ предыдущей строки (иначе
//   прыгал вниз - баг END этапа 14)
//   стрелки ВВЕРХ/ВНИЗ сохраняют колонку с зажимом к длине строки
//   Ins переключает ВСТАВКА/ЗАМЕНА (новое в 16c; замена не трогает
//   '\n' и конец документа)
//
// Экран рисует main.rs: строка 0 - шапка, 1..22 - текст (TEXT_ROWS),
// 23 - статус, 24 - подсказка; курсор - аппаратный VGA-курсор.
// Клавиши - контракт KEY_* из kbd.rs (kbd_read_key).
// Модуль чистый (без VGA) - тестируется на host'е сценариями
// харнесса этапа 14.
// ============================================================

use crate::kbd;
use alloc::vec::Vec;

pub const SCR_W: usize = 80;
pub const TEXT_ROWS: usize = 22; // строки экрана 1..22
pub const ED_CAP: usize = 16384; // максимум документа (16 КБ)

pub struct EdDoc {
    pub doc: Vec<u8>,      // CP866
    pub cur: usize,        // позиция курсора: индекс в doc
    pub view_top: usize,   // номер первой видимой строки документа
    pub insert_mode: bool, // true = ВСТАВКА (Ins переключает)
    pub modified: bool,    // были правки (16d: сохранение по F5/Esc-S)
}

impl EdDoc {
    /// Новый пустой файл.
    pub fn new() -> EdDoc {
        EdDoc {
            doc: Vec::new(),
            cur: 0,
            view_top: 0,
            insert_mode: true,
            modified: false,
        }
    }

    /// Открыть из прочитанного файла (байты CP866 как есть).
    /// Больше ED_CAP - обрезается (полный файл в редактор не влез).
    pub fn open(bytes: &[u8]) -> EdDoc {
        let mut d = EdDoc::new();
        for &b in bytes {
            if d.doc.len() >= ED_CAP {
                break;
            }
            d.doc.push(b);
        }
        d
    }

    // ---------- геометрия строк (порт edit.c) ----------

    /// Начало строки, содержащей позицию i.
    fn line_start(&self, i: usize) -> usize {
        let mut s = i;
        while s > 0 && self.doc[s - 1] != b'\n' {
            s -= 1;
        }
        s
    }

    /// Конец строки (позиция '\n' или конец документа).
    fn line_end(&self, i: usize) -> usize {
        let mut e = i;
        while e < self.doc.len() && self.doc[e] != b'\n' {
            e += 1;
        }
        e
    }

    /// Номер строки позиции (по числу '\n' до неё).
    fn line_of(&self, i: usize) -> usize {
        let mut n = 0usize;
        for k in 0..i {
            if self.doc[k] == b'\n' {
                n += 1;
            }
        }
        n
    }

    /// Видимая колонка: '\r' не занимает колонку (баг CRLF этапа 14).
    fn vis_col_of(&self, ci: usize) -> usize {
        let s = self.line_start(ci);
        let mut col = 0usize;
        for k in s..ci {
            if self.doc[k] != b'\r' {
                col += 1;
            }
        }
        col
    }

    // ---------- правки ----------

    /// Ввод символа. ВСТАВКА - вставить; ЗАМЕНА - перезаписать
    /// (кроме '\n' и конца документа - там вставка).
    pub fn insert(&mut self, c: u8) -> bool {
        if self.doc.len() >= ED_CAP {
            return false;
        }
        let ovr_hit = !self.insert_mode
            && self.cur < self.doc.len()
            && self.doc[self.cur] != b'\n';
        if ovr_hit {
            self.doc[self.cur] = c;
            self.cur += 1;
        } else {
            self.doc.insert(self.cur, c);
            self.cur += 1;
        }
        self.modified = true;
        true
    }

    /// Backspace: убрать символ перед курсором.
    pub fn backspace(&mut self) {
        if self.cur > 0 {
            self.doc.remove(self.cur - 1);
            self.cur -= 1;
            self.modified = true;
        }
    }

    /// Delete: убрать символ под курсором.
    pub fn delete_at(&mut self) {
        if self.cur < self.doc.len() {
            self.doc.remove(self.cur);
            self.modified = true;
        }
    }

    /// Обработка клавиши по контракту kbd.rs. Esc не здесь:
    /// меню обрабатывает main.rs. Неизвестные клавиши игнорируются
    /// (Caps/Num/странные - как в edit.c).
    pub fn key(&mut self, k: i32) {
        if k > 0 {
            self.insert(k as u8);
            return;
        }
        match k {
            kbd::KEY_ENTER => {
                self.insert(b'\n');
            }
            kbd::KEY_BACKSPACE => self.backspace(),
            kbd::KEY_DELETE => self.delete_at(),
            kbd::KEY_TAB => {
                // как в edit.c: Tab = два пробела
                self.insert(b' ');
                self.insert(b' ');
            }
            kbd::KEY_LEFT => {
                if self.cur > 0 {
                    self.cur -= 1;
                }
            }
            kbd::KEY_RIGHT => {
                if self.cur < self.doc.len() {
                    self.cur += 1;
                }
            }
            kbd::KEY_HOME => {
                self.cur = self.line_start(self.cur);
            }
            kbd::KEY_END => {
                self.cur = self.line_end(self.cur);
            }
            kbd::KEY_UP => {
                let s = self.line_start(self.cur);
                if s > 0 {
                    let ps = self.line_start(s - 1);
                    let col = self.cur - s;
                    let plen = (s - 1) - ps;
                    self.cur = ps + if col < plen { col } else { plen };
                }
            }
            kbd::KEY_DOWN => {
                let e = self.line_end(self.cur);
                if e < self.doc.len() {
                    let col = self.cur - self.line_start(self.cur);
                    let s2 = e + 1;
                    let e2 = self.line_end(s2);
                    let l2 = e2 - s2;
                    self.cur = s2 + if col < l2 { col } else { l2 };
                }
            }
            kbd::KEY_INSERT => {
                self.insert_mode = !self.insert_mode;
            }
            _ => {}
        }
    }

    // ---------- экран ----------

    /// Подтяжка окна к строке курсора (порт redraw из edit.c).
    fn clamp_view(&mut self) {
        // курсор НА '\n' - конец предыдущей строки: считаем по
        // предыдущему символу, иначе линия прыгает вниз (баг END)
        let mut ci = self.cur;
        if ci > 0 && ci < self.doc.len() && self.doc[ci] == b'\n' {
            ci -= 1;
        }
        let li = self.line_of(ci);
        if li < self.view_top {
            self.view_top = li;
        }
        if li > self.view_top + TEXT_ROWS - 1 {
            self.view_top = li - (TEXT_ROWS - 1);
        }
    }

    /// 22 видимые строки документа ('\r' убраны; пустые - пустые Vec).
    /// Окно подтягивается к курсору ЗДЕСЬ (как в redraw edit.c:
    /// сначала clamp, потом рендер) - порядок вызова с cursor_pos
    /// не важен, обе функции идемпотентны.
    pub fn visible_rows(&mut self) -> Vec<Vec<u8>> {
        self.clamp_view();
        let mut rows: Vec<Vec<u8>> = Vec::new();
        let mut pos = 0usize;
        for _ in 0..self.view_top {
            if pos >= self.doc.len() {
                break;
            }
            pos = self.line_end(pos) + 1;
        }
        for _ in 0..TEXT_ROWS {
            if pos < self.doc.len() {
                let e = self.line_end(pos);
                let mut line: Vec<u8> = Vec::new();
                for k in pos..e {
                    if self.doc[k] != b'\r' {
                        line.push(self.doc[k]);
                    }
                }
                rows.push(line);
                pos = e + 1;
            } else {
                rows.push(Vec::new());
            }
        }
        rows
    }

    /// Экранная позиция курсора (строка 1..22, колонка 0..79)
    /// с подтяжкой окна. Порт расчёта из redraw (edit.c).
    pub fn cursor_pos(&mut self) -> (usize, usize) {
        self.clamp_view();
        let mut ci = self.cur;
        if ci > 0 && ci < self.doc.len() && self.doc[ci] == b'\n' {
            ci -= 1;
        }
        let li = self.line_of(ci);
        let row = 1 + (li - self.view_top);
        let mut col = self.vis_col_of(ci);
        if ci != self.cur {
            col += 1; // курсор на '\n': колонка за концом строки
        }
        if col > SCR_W - 1 {
            col = SCR_W - 1;
        }
        (row, col)
    }

    /// Число строк документа (для статуса/тестов).
    pub fn line_count(&self) -> usize {
        self.line_of(self.doc.len()) + if self.doc.is_empty() { 0 } else { 1 }
    }

    /// 16d: файл успешно сохранён на диск - снять признак правок
    /// (статусная строка и логика "не закрывать с потерями").
    pub fn mark_saved(&mut self) {
        self.modified = false;
    }
}

// ---------- аппаратный курсор VGA ----------

/// Позиция аппаратного курсора через CRT-контроллер (0x3D4/0x3D5).
/// В host-тесте - no-op.
#[cfg(not(target_os = "linux"))]
pub fn hw_cursor(pos: usize) {
    unsafe {
        out8(0x3D4, 0x0F);
        out8(0x3D5, (pos & 0xFF) as u8);
        out8(0x3D4, 0x0E);
        out8(0x3D5, ((pos >> 8) & 0xFF) as u8);
    }
}

#[cfg(target_os = "linux")]
pub fn hw_cursor(_pos: usize) {}

#[cfg(not(target_os = "linux"))]
unsafe fn out8(port: u16, v: u8) {
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") v,
            options(nomem, nostack, preserves_flags)
        );
    }
}
