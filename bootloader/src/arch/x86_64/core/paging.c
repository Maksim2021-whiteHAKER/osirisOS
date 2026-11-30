// core/paging.c — этап 13: страничная адресация
// Identity-карта 0..64 МБ: каждый виртуальный адрес = своему физическому.
// Включается в core_start.asm ДО main (CR3 + CR0.PG), поэтому:
//  - никаких выводов и обращений к консоли здесь нет;
//  - прерываний ещё нет (IF выключен с stage2, IDT появится в main);
//  - прыжок после включения PG безопасен: следующий адрес уже замаплен.
#include "paging.h"

unsigned int page_dir[1024] __attribute__((aligned(4096)));
unsigned int page_tables[PAGING_TABLES][1024] __attribute__((aligned(4096)));

unsigned int init_paging(void){
    // каталог: всё обнуляем, потом заполняем первые PAGING_TABLES записей
    for (unsigned int i = 0; i < 1024; i++) page_dir[i] = 0;

    for (unsigned int t = 0; t < PAGING_TABLES; t++){
        // таблица t: страницы с физическими адресами t*4МБ .. t*4МБ+4МБ
        for (unsigned int e = 0; e < 1024; e++){
            page_tables[t][e] = ((t << 22) | (e << 12)) | PTE_FLAGS;
        }
        // запись каталога: физ. адрес таблицы | флаги
        page_dir[t] = ((unsigned int)page_tables[t]) | PTE_FLAGS;
    }

    // физический адрес каталога для CR3 (identity: = линейному)
    return (unsigned int)page_dir;
}
