// scripts/heap_host_test.c — хост-харнесс кучи (этап 15)
// Тот же heap.c, что в ядре, собранный обычным gcc: вместо абсолютного
// адреса 0x400000 (-DHEAP_HOST_TEST) используется статический массив.
// Запуск (Linux / WSL / MinGW):
//   gcc -O2 -Wall -Wextra -DHEAP_HOST_TEST heap_host_test.c -o heap_test
//   ./heap_test
/* путь к heap.c: по умолчанию тест лежит в <корень репо>/scripts/
   (рядом с bootloader/). Если собрать heap.c рядом с тестом -
   добавь -DHEAP_TEST_LOCAL (heap.c в том же каталоге или через -I) */
#ifdef HEAP_TEST_LOCAL
#include "heap.c"
#else
#include "../bootloader/src/arch/x86_64/core/heap.c"
#endif
#include <stdio.h>
#include <string.h>
#include <stdint.h>

static int failures = 0;
#define CHECK(cond, msg) do{ \
    if (cond) printf("  OK   %s\n", (msg)); \
    else { printf("  FAIL %s\n", (msg)); failures++; } }while(0)

/* детерминированный xorshift32: прогон воспроизводим */
static uint32_t rng = 0x12345678u;
static uint32_t xr(void){
    rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5;
    return rng;
}

#define MAX_LIVE 2048
static struct { uint8_t *ptr; uint32_t size; uint8_t pat; } live[MAX_LIVE];
static int n_live = 0;

static void live_add(uint8_t *p, uint32_t sz, uint8_t pat){
    live[n_live].ptr = p; live[n_live].size = sz; live[n_live].pat = pat; n_live++;
}
static void live_remove(int i){
    live[i] = live[n_live - 1]; n_live--;
}
/* все живые блоки хранят свой паттерн: перекрытий быть не должно */
static int live_verify(void){
    for (int i = 0; i < n_live; i++)
        for (uint32_t j = 0; j < live[i].size; j += 61)
            if (live[i].ptr[j] != live[i].pat) return -1;
    return 0;
}

int main(void){
    uint32_t fb0, ub0, nb0, fb1, ub1, nb1;

    printf("== хост-тест кучи: HEAP_SIZE=%u байт ==\n", (unsigned)HEAP_SIZE);

    /* 1. инициализация */
    heap_init();
    heap_stats(&fb0, &ub0, &nb0);
    printf("старт: свободно %u, занято %u, блоков %u\n",
           (unsigned)fb0, (unsigned)ub0, (unsigned)nb0);
    CHECK(nb0 == 1 && fb0 == (uint32_t)(HEAP_SIZE - HDR_SIZE),
          "init: один свободный блок на весь регион");

    /* 2. одиночная аллокация */
    uint8_t *p1 = kmalloc(1);
    CHECK(p1 != 0 && ((uintptr_t)p1 & 7) == 0, "kmalloc(1): payload выровнен на 8");
    memset(p1, 0xAB, 1);
    CHECK(kfree(p1) == 0, "kfree: одиночный блок освобождён");
    heap_stats(&fb1, &ub1, &nb1);
    CHECK(nb1 == 1 && fb1 == fb0,
          "после alloc+free куча слилась обратно в ОДИН блок (нет дыр)");

    /* 3. защита: двойное kfree и чужие указатели не портят кучу */
    uint8_t *p2 = kmalloc(64);
    kfree(p2);
    CHECK(kfree(p2) == -2, "двойное kfree поймано (-2)");
    CHECK(kfree((void*)((uint8_t*)p2 + 8)) == -1,
          "указатель внутрь чужого payload отброшен (-1)");
    CHECK(kfree((void*)(uintptr_t)0x0009) == -1, "указатель вне кучи отброшен (-1)");
    CHECK(kfree((void*)((uint8_t*)p2 + 1)) == -1, "невыровненный указатель отброшен (-1)");
    heap_stats(&fb1, &ub1, &nb1);
    CHECK(nb1 == 1 && fb1 == fb0, "после атак список свободных не повреждён");

    /* 4. стресс: 20000 случайных alloc/free с проверкой паттернов */
    int verified_ok = 1;
    for (uint32_t round = 0; round < 20000; round++){
        if (xr() % 3 != 0 && n_live < MAX_LIVE){
            uint32_t sz = 1 + xr() % 4000;
            uint8_t *p = kmalloc(sz);
            if (p){
                uint8_t pat = (uint8_t)(round * 7 + 3);
                memset(p, pat, sz);
                live_add(p, sz, pat);
            }
        } else if (n_live > 0){
            int i = (int)(xr() % (uint32_t)n_live);
            if (kfree(live[i].ptr) != 0) verified_ok = 0;
            live_remove(i);
        }
        if (round % 997 == 0 && live_verify() != 0) verified_ok = 0;
    }
    CHECK(verified_ok, "стресс 20000 раундов: ни одного перекрытия/ошибки kfree");
    {
        uint32_t bad = 0;
        while (n_live > 0){
            int i = (int)(xr() % (uint32_t)n_live);
            if (kfree(live[i].ptr) != 0) bad++;
            live_remove(i);
        }
        CHECK(bad == 0, "освобождение всех живых блоков без ошибок");
    }
    heap_stats(&fb1, &ub1, &nb1);
    CHECK(nb1 == 1 && fb1 == fb0,
          "после стресса куча слилась в ОДИН блок, потерь нет");

    /* 5. исчерпание: крупный запрос вернёт NULL; хвостовой остаток
          (меньше 4096) может быть захвачен мелким запросом - это норма */
    uint8_t *big[4096];
    uint32_t n = 0;
    while (n < 4096 && (big[n] = kmalloc(4096)) != 0) n++;
    printf("  ... захвачено больших блоков: %u (по 4096 байт)\n", (unsigned)n);
    CHECK(kmalloc(4096) == 0, "исчерпание: крупный запрос вернул NULL");
    uint8_t *rest_p = kmalloc(1);           /* добить хвостовой остаток */
    {
        uint32_t bad = 0;
        for (uint32_t i = 0; i < n; i++) if (kfree(big[i]) != 0) bad++;
        if (rest_p && kfree(rest_p) != 0) bad++;
        CHECK(bad == 0, "обратное освобождение всех блоков без ошибок");
    }
    heap_stats(&fb1, &ub1, &nb1);
    CHECK(nb1 == 1 && fb1 == fb0, "после исчерпания куча снова один блок");

    if (failures == 0) printf("\nИТОГ: ВСЕ ПРОВЕРКИ ПРОЙДЕНЫ\n");
    else               printf("\nИТОГ: ПРОВАЛОВ: %d\n", failures);
    return failures ? 1 : 0;
}
