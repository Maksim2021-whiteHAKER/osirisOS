; ============================================================
; dvoe.bin - демонстрация кооперативной многозадачности (18б).
;
; Запуск: `run dvoe.bin dvoe.bin` - ЯДРО создаёт два процесса,
; каждый в СВОЁМ адресном пространстве (личные таблицы страниц:
; образ ядра supervisor, программа на 0x300000 U/S), и запускает
; первый; второй стартует при первом переключении.
; Программа делает 5 шагов, после каждого уступает CPU слотом
; 16 (yield). На экране шаги чередуются:
;   PID 21: shag 1
;   PID 22: shag 1
;   PID 21: shag 2
;   ...
; Код выхода = 5 (число шагов) - boot-тест 18б сверяет.
;
; Сборка: nasm -f bin dvoe.asm -o fsroot\dvoe.bin (затем mkofs).
; Контракт входа (osapi.h): RBX = версия ABI (6),
; SS:RSP = 0x1B:0x3F0000, RFLAGS.IF = 0. Вызов: INT 0x30.
; ============================================================
[bits 64]
[org 0x300000]

_start:
    ; минимум ABI v6 (yield)
    cmp rbx, 6
    jb .abi_bad
    jmp .abi_ok
.abi_bad:
    mov rax, 13             ; выход
    mov rbx, 1              ; код 1 = не та версия ABI
    int 0x30
.abi_ok:
    lea rbx, [msg_hi]       ; приветствие (UTF-8)
    mov rax, 1
    int 0x30

    ; слот 15: мой PID
    mov rax, 15
    int 0x30
    mov r12, rax            ; PID в r12

    mov r13, 1              ; шаг: 1..5
.loop:
    lea rbx, [msg_pid]      ; "PID "
    mov rax, 0              ; print_string (CP866)
    int 0x30
    mov rbx, r12
    mov rax, 2              ; print_uint
    int 0x30
    lea rbx, [msg_step]     ; ": shag "
    mov rax, 0
    int 0x30
    mov rbx, r13
    mov rax, 2              ; print_uint
    int 0x30
    lea rbx, [msg_nl]
    mov rax, 0
    int 0x30

    ; слот 16: yield - CPU уходит соседу; ядро вернётся сюда после
    ; переключения (RAX = 0). Без соседей - холостой возврат.
    mov rax, 16
    int 0x30

    inc r13
    cmp r13, 5
    jbe .loop

    ; готово: выход с кодом 5 (число шагов) - сверяет boot-тест 18б
    mov rax, 13
    mov rbx, 5
    int 0x30
    ; контроль: сюда добраться не должны
    jmp $

msg_hi:  db "dvoe.bin: 5 shagov, posle kazhdogo - yield (slot 16).", 10, 0
msg_pid: db "PID ", 0
msg_step: db ": shag ", 0
msg_nl:  db 10, 0
