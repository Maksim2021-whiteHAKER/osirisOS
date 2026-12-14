; ============================================================
; ring3.asm - первая программа Осириса в КОЛЬЦЕ 3 (этап 17a).
;
; Сборка (nasm есть у всех, кто собирает stage2):
;   nasm -f bin ring3.asm -o fsroot\ring3.bin
; затем buildHDD_rust.bat как обычно - mkofs положит программу
; в ОФС. Ядро 17a грузит её на 0x200000 и запускает через iretq.
;
; Контракт входа (аналог этапа 14, osapi.h):
;   RBX = версия ABI (6), DS/ES/FS/GS = 0x1B,
;   SS:RSP = 0x1B:0x3F0000, RFLAGS.IF = 0.
; Вызов ядра: INT 0x30, RAX = слот, RBX/RCX/RDX = аргументы,
; результат в RAX. Слоты 0..12 + 13 = выход + 14 = аргументы
; программы (17d): RBX=буфер, RCX=max -> сколько байт скопировано.
; 15 = PID процесса (18a): RAX = монотонный номер запуска.
; 16 = yield (18б): уступка CPU следующему Ready (без соседей -
; холостой возврат). Код выхода = 42 + число байт аргументов
; (42 - тест ядра 17a t2).
; 18б: программа грузится на 0x300000 (личные страницы процесса,
; U/S); образ ядра 0x200000-0x21E000 в тех же таблицах supervisor
; и ring 3 недоступен.
; ============================================================
[bits 64]
[org 0x300000]

_start:
    ; проверка версии ABI (как требует osapi.h: program проверяет);
    ; минимум v6 (18б) - программа не обязана работать без yield
    cmp rbx, 6
    jb .abi_bad
    jmp .abi_ok
.abi_bad:
    mov rax, 13             ; выход
    mov rbx, 1              ; код 1 = не та версия ABI
    int 0x30
.abi_ok:
    lea rbx, [msg_hi]       ; слот 1: print_utf8
    mov rax, 1
    int 0x30

    ; --- 18a: слот 15 - PID процесса из таблицы ядра ---
    lea rbx, [msg_pid]
    mov rax, 1              ; print_utf8
    int 0x30
    mov rax, 15             ; get_pid -> RAX
    int 0x30
    mov rbx, rax
    mov rax, 2              ; print_uint
    int 0x30
    lea rbx, [msg_nl]
    mov rax, 0              ; print_string (CP866)
    int 0x30

    ; слот 5: ofs_read("привет.txt", fbuf, 2048) -> размер
    lea rbx, [fname]
    lea rcx, [fbuf]
    mov rdx, 2048
    mov rax, 5
    int 0x30
    mov r12, rax            ; размер или -1/-2/-3

    lea rbx, [msg_file]     ; "Файл привет.txt прочитан из ОФС: "
    mov rax, 1
    int 0x30
    mov rbx, r12
    mov rax, 3              ; слот 3: print_int (может быть -1..-3)
    int 0x30
    test r12, r12
    js .nofile              ; отрицательный - файла нет/ошибка
    lea rbx, [msg_nl]
    mov rax, 0              ; слот 0: print_string (CP866)
    int 0x30
    lea rbx, [fbuf]         ; содержимое файла как есть (CP866)
    mov rax, 0
    int 0x30
.nofile:
    lea rbx, [msg_free]
    mov rax, 1
    int 0x30
    mov rax, 8              ; слот 8: ofs_free_blocks
    int 0x30
    mov rbx, rax
    mov rax, 2              ; слот 2: print_uint
    int 0x30
    lea rbx, [msg_nl]
    mov rax, 0
    int 0x30

    ; --- 17d: слот 14 - аргументы из командной строки оболочки ---
    ; "run ring3.bin привет, мир" -> ядро отдало строку сюда
    lea rbx, [argbuf]
    mov rcx, 256
    mov rax, 14
    int 0x30
    mov r13, rax            ; сколько байт скопировано (или -1)
    lea rbx, [msg_args]
    mov rax, 1              ; print_utf8
    int 0x30
    mov rbx, r13
    mov rax, 3              ; print_int
    int 0x30
    lea rbx, [msg_bt]
    mov rax, 0              ; print_string (CP866)
    int 0x30
    test r13, r13
    jle .noargs             ; 0 или ошибка - аргументов нет
    lea rbx, [argbuf]       ; сама строка (CP866 как набрали)
    mov rax, 0
    int 0x30
    lea rbx, [msg_nl]
    mov rax, 0
    int 0x30
    jmp .exitcode
.noargs:
    lea rbx, [msg_none]
    mov rax, 0
    int 0x30
.exitcode:
    mov rax, r13            ; n (>=0) -> код выхода 42 + n
    xor rdx, rdx            ; отрицательный n -> 0
    cmp rax, 0
    cmovl rax, rdx
    add rax, 42
    mov r13, rax

    ; слот 11: set_cursor(10*80) - строка 10, колонка 0
    mov rbx, 800
    mov rax, 11
    int 0x30
    lea rbx, [msg_cur]
    mov rax, 1
    int 0x30

    lea rbx, [msg_key]
    mov rax, 1
    int 0x30
.wait:
    mov rax, 10             ; слот 10: read_key (0 = клавиш нет)
    int 0x30
    test rax, rax
    jz .wait
    mov r12, rax            ; код клавиши (Enter = -2)
    lea rbx, [msg_code]
    mov rax, 1
    int 0x30
    mov rbx, r12
    mov rax, 3              ; print_int
    int 0x30
    lea rbx, [msg_nl]
    mov rax, 0
    int 0x30

    ; выход: слот 13, код 42 + байты аргументов (t2 ядра ждёт 42)
    mov rax, 13
    mov rbx, r13
    int 0x30

; --- строки: русские в UTF-8 (ядро конвертирует слотом 1);
;     имя файла тоже UTF-8 - ТАК ЖЕ хранят имена mkofs.py и таблица
;     ОФС (проверено host-тестом 17a: ofs_find сравнивает байты
;     таблицы как есть) ---
msg_hi:   db "Программа ring3.bin: работаю в КОЛЬЦЕ 3, вызовы ядра - int 0x30.", 10, 0
msg_pid:  db "PID процесса: ", 0
msg_file: db "Файл привет.txt прочитан из ОФС (размер): ", 0
msg_free: db "Свободных блоков ОФС: ", 0
msg_args: db "Аргументы программы: ", 0
msg_bt:   db 0x20, 0xA1, 0xA0, 0xA9, 0xE2, 10, 0          ; " байт" CP866 - слот 0 печатает шрифтом CP866, UTF-8 тут давал блоки (17d.2)
msg_none: db 0x80, 0xE0, 0xA3, 0xE3, 0xAC, 0xA5, 0xAD, 0xE2, 0xAE, 0xA2, 0x20, 0xAD, 0xA5, 0xE2, ".", 10, 0  ; "Аргументов нет." CP866 (17d.2)
msg_cur:  db "Курсор установлен слотом 11 (строка 10).", 10, 0
msg_key:  db "Нажмите Enter - программа читает клавиши через ABI (слот 10): ", 0
msg_code: db "Код клавиши: ", 0
msg_nl:   db 10, 0
fname:    db 0xD0,0xBF,0xD1,0x80,0xD0,0xB8,0xD0,0xB2,0xD0,0xB5,0xD1,0x82, ".txt", 0   ; привет.txt (UTF-8)
fbuf:     times 2048 db 0                                ; буфер файла
argbuf:   times 256 db 0                                 ; буфер аргументов (17d)
