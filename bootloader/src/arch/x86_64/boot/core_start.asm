; core_start.asm
; v1.1.8-ЧЕРНОВИК (этап 13): добавлено включение страничной адресации
; перед main. Всё остальное - без изменений относительно v1.1.7.
[bits 32]
[extern main]
[extern init_paging]      ; core/paging.c: строит каталог+таблицы в .bss

global _start

_start:
    mov ax, 0x10 ; DATA_SEG
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    mov esp, 0x90000

    ; ===== этап 13: страничная адресация - включаем ДО main =====
    ; Безопасность окна: IF выключен ещё с stage2, IDT появится только
    ; в main - прерываний нет. Карта identity 0..64 МБ (paging.c):
    ; следующий после включения адрес уже замаплен, page fault
    ; невозможен. Ядро 0x20000, стек 0x90000, программы 0x100000,
    ; VGA 0xB8000 - всё внутри карты. Физический = линейный (GDT плоская).
    call init_paging             ; eax = физ.адрес каталога (4КБ-выровнен)
    mov cr3, eax                 ; CR3 = каталог страниц
    mov eax, cr0
    or  eax, 0x80000000          ; CR0.PG - трансляция включена
    mov cr0, eax

    call main
    cli
    hlt
    jmp $

; ===== этап 12: трамплин запуска программ с передачей ABI =====
; void abi_call_program(void* prog)
;   - кладёт в EBX адрес таблицы ABI (g_abi_table из shell.c),
;     в ECX версию ABI (g_abi_version) и вызывает prog.
;   - EBX/ECX сохраняет: для C-кода вокруг вызова они callee-saved,
;     программу просим беречь их тоже (контракт ABI).
[extern g_abi_table]
[extern g_abi_version]
[global abi_call_program]

abi_call_program:
    mov eax, [esp+4]          ; адрес программы (аргумент cdecl - читать
                              ; ДО push'ей, пока [esp+4] = первый аргумент!
                              ; после push ebx/push ecx это уже [esp+12],
                              ; а [esp+8] - адрес ВОЗВРАТА. Проверено
                              ; хост-тестом scripts/ofs12_tramp_*.py)
    push ebx
    push ecx
    mov ebx, g_abi_table      ; EBX = таблица ABI (адрес массива указателей)
    mov ecx, [g_abi_version]  ; ECX = версия ABI
    call eax                  ; плоская GDT: программа как обычная функция
    pop ecx
    pop ebx
    ret
