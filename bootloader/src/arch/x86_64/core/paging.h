// core/paging.h — этап 13: страничная адресация
#ifndef PAGING_H
#define PAGING_H
#include "../lib/common.h"

// 16 таблиц страниц по 4 МБ = identity-карта 0..64 МБ.
// Этого хватает с запасом: ядро 0x20000, стек 0x90000, программы 0x100000,
// VGA 0xB8000 — всё в первых 4 МБ. Больше — увеличь PAGING_TABLES.
#define PAGING_TABLES  16

// флаги: P=присутствует (bit0), R/W=доступна на запись (bit1),
// U/S=0 — только супервизор (кольцо 0; пользовательского режима пока нет)
#define PTE_PRESENT    0x001
#define PTE_WRITE      0x002
#define PTE_FLAGS      (PTE_PRESENT | PTE_WRITE)

// строит каталог + таблицы в .bss, возвращает ФИЗИЧЕСКИЙ адрес каталога
// (плоская GDT: физический = линейный, identity-трансляция)
unsigned int init_paging(void);

// 4КБ-выровненные массивы (требование CR3 и маски адресов страниц)
extern unsigned int page_dir[1024];
extern unsigned int page_tables[PAGING_TABLES][1024];

#endif
