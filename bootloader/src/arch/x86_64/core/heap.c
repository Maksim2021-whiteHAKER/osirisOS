// core/heap.c — этап 15: куча ядра kmalloc/kfree
// Алгоритм: двусвязный список свободных блоков, отсортированный по
// возрастанию адресов. Поиск first-fit; крупный блок расщепляется,
// при освобождении блок сливается с соседями по адресу (иначе куча
// дырявится за минуты работы).
//
// Карта блока (заголовок, payload выровнен на 8):
//   magic - HEAP_MAGIC (занят) или HEAP_MAGIC_FREED (в свободном списке);
//   size  - размер payload, кратен 8;
//   next/prev - соседние СВОБОДНЫЕ блоки (в занятых не используются).
// kfree проверяет границы региона, выравнивание и magic: чужой указатель
// или двойное kfree возвращают код ошибки и НЕ портят список.
//
// Безопасность по прерываниям (этап 15): аллокации только из main-loop
// кода ядра; обработчики IRQ не аллоцируют (клавиатура лишь читает
// сканкоды). Когда появятся аллокации из прерываний (этап 17) -
// обернуть kmalloc/kfree в cli/sti.
//
// Хост-тест: этот же файл собирается обычным gcc с -DHEAP_HOST_TEST -
// вместо абсолютного адреса 0x400000 используется статический массив;
// вся логика списка, слияния и защиты не меняется. См. scripts/.
#include "heap.h"

#define ALIGN             8u            /* выравнивание payload           */
#define HEAP_MAGIC        0x4F534B31u   /* 'OSK1' - блок занят           */
#define HEAP_MAGIC_FREED  0x4F534B30u   /* 'OSK0' - блок в свободном списке */

typedef struct heap_hdr {
    uintptr_t magic;
    uintptr_t size;     /* размер payload, кратен 8                        */
    uintptr_t next;     /* следующий свободный блок по адресу, 0 = нет     */
    uintptr_t prev;     /* предыдущий свободный блок, 0 = нет              */
} heap_hdr_t;

/* в ядре (32 бита) заголовок = 16 байт; на хосте 64-бит - свой размер,
   логика от него не зависит */
#define HDR_SIZE ((sizeof(heap_hdr_t) + 7u) & ~(uintptr_t)7u)

#ifdef HEAP_HOST_TEST
static uint8_t heap_storage[HEAP_SIZE] __attribute__((aligned(8)));
static uintptr_t heap_base = (uintptr_t)heap_storage;
#else
static uintptr_t heap_base = HEAP_START;   /* 0x400000, identity-карта */
#endif
#define HEAP_LIMIT (heap_base + (uintptr_t)HEAP_SIZE)

static heap_hdr_t *free_head = 0;   /* голова списка свободных (по адресу) */
static int heap_ready = 0;

static uintptr_t align8(uintptr_t n){
    return (n + 7u) & ~(uintptr_t)7u;
}

void heap_init(void){
    /* весь регион - один свободный блок */
    heap_hdr_t *b = (heap_hdr_t*)heap_base;
    b->magic = HEAP_MAGIC_FREED;
    b->size  = (uintptr_t)HEAP_SIZE - HDR_SIZE;
    b->next  = 0;
    b->prev  = 0;
    free_head  = b;
    heap_ready = 1;
}

void *kmalloc(uint32_t size){
    if (!heap_ready || size == 0) return 0;
    uintptr_t need = align8(size);

    /* first-fit: список отсортирован по адресам, берём первый подходящий */
    heap_hdr_t *b = free_head;
    while (b != 0 && b->size < need) b = (heap_hdr_t*)b->next;
    if (b == 0) return 0;               /* нет места - честный отказ */

    uintptr_t rest = b->size - need;
    if (rest >= HDR_SIZE + ALIGN){
        /* расщепление: хвост остаётся в списке, голова уходит под аллокацию */
        heap_hdr_t *tail = (heap_hdr_t*)((uintptr_t)b + HDR_SIZE + need);
        tail->magic = HEAP_MAGIC_FREED;
        tail->size  = rest - HDR_SIZE;
        tail->next  = b->next;
        tail->prev  = b->prev;
        if (tail->next) ((heap_hdr_t*)tail->next)->prev = (uintptr_t)tail;
        if (tail->prev) ((heap_hdr_t*)tail->prev)->next = (uintptr_t)tail;
        else free_head = tail;
        b->size = need;
    } else {
        /* блок целиком: payload чуть больше запроса - это нормально */
        if (b->next) ((heap_hdr_t*)b->next)->prev = b->prev;
        if (b->prev) ((heap_hdr_t*)b->prev)->next = b->next;
        else free_head = (heap_hdr_t*)b->next;
    }

    b->magic = HEAP_MAGIC;              /* теперь занят */
    return (void*)((uint8_t*)b + HDR_SIZE);
}

int kfree(void *ptr){
    if (ptr == 0) return 0;             /* free(NULL) - норма */

    uintptr_t a = (uintptr_t)ptr;
    if ((a & 7u) != 0) return -1;                        /* не выровнен    */
    if (a < heap_base + HDR_SIZE) return -1;             /* ниже кучи      */
    if (a > HEAP_LIMIT) return -1;                       /* выше кучи      */
    heap_hdr_t *b = (heap_hdr_t*)(a - HDR_SIZE);
    if (b->magic == HEAP_MAGIC_FREED) return -2;         /* двойное kfree  */
    if (b->magic != HEAP_MAGIC) return -1;               /* чужой указатель */

    /* вставка в список по возрастанию адресов */
    heap_hdr_t *cur = free_head, *prv = 0;
    while (cur != 0 && (uintptr_t)cur < (uintptr_t)b){
        prv = cur;
        cur = (heap_hdr_t*)cur->next;
    }
    b->magic = HEAP_MAGIC_FREED;
    b->next = (uintptr_t)cur;
    b->prev = (uintptr_t)prv;
    if (cur) cur->prev = (uintptr_t)b;
    if (prv) prv->next = (uintptr_t)b;
    else free_head = b;

    /* слияние со СЛЕДУЮЩИМ, если примыкает вплотную */
    if (cur && (heap_hdr_t*)((uintptr_t)b + HDR_SIZE + b->size) == cur){
        b->size += HDR_SIZE + cur->size;
        b->next  = cur->next;
        if (cur->next) ((heap_hdr_t*)cur->next)->prev = (uintptr_t)b;
    }
    /* слияние с ПРЕДЫДУЩИМ, если примыкает вплотную */
    if (prv && (heap_hdr_t*)((uintptr_t)prv + HDR_SIZE + prv->size) == b){
        prv->size += HDR_SIZE + b->size;
        prv->next  = b->next;
        if (b->next) ((heap_hdr_t*)b->next)->prev = (uintptr_t)prv;
    }
    return 0;
}

void heap_stats(uint32_t *free_bytes, uint32_t *used_bytes, uint32_t *blocks){
    uintptr_t fb = 0;
    uint32_t n = 0;
    for (heap_hdr_t *b = free_head; b != 0; b = (heap_hdr_t*)b->next){
        fb += b->size;
        n++;
    }
    if (free_bytes) *free_bytes = (uint32_t)fb;
    if (used_bytes) *used_bytes = (uint32_t)((uintptr_t)HEAP_SIZE - fb);
    if (blocks)     *blocks     = n;
}
