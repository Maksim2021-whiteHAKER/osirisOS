// x86_64/core/ofs.c
// ОФС - Осирис Файловая Система. Этапы 1-10: разметка, чтение, запись, удаление,
// допись, инфо, копирование, переименование, проверка целостности, исправление,
// загрузка программ.
// Файлы лежат в области данных ПОДРЯД от своего стартового блока
// (без цепочек - как FAT, только проще). Имена хранятся на диске в UTF-8,
// на экране и во вводе - CP866, конвертация через console.c.
// Запись: свободное место ищем first-fit по битовой карте, потом пишем
// данные, обновляем битмап и одну запись таблицы прямо на диск.
#include "../lib/common.h"
#include "console.h"
#include "ata.h"
#include "ofs.h"

static uint8_t ofs_super[512];       // суперблок
static uint8_t ofs_bitmap[8 * 512];  // битовая карта (8 секторов)
static uint8_t ofs_table[16 * 512];  // таблица файлов целиком (8 КиБ)
static int ofs_ready = 0;
static uint32_t ofs_total_blocks = 0; // размер области данных из суперблока

// u32 из байтов little-endian (без выравнивания и packed struct)
static uint32_t rd32(const uint8_t *p){
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8)
         | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

// u32 в байты little-endian
static void wr32(uint8_t *p, uint32_t v){
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}

// сравнение строк как в shell: до нуля, посимвольно
static int ofs_strcmp(const char *a, const char *b){
    while (*a && *b && *a == *b) { a++; b++; }
    return *a - *b;
}

int ofs_mount(void){
    if (ata_read_sector(OFS_SUPER_LBA, ofs_super) != 0) return -1;

    // магия "OFS1" и версия 1
    if (ofs_super[0] != 'O' || ofs_super[1] != 'F' ||
        ofs_super[2] != 'S' || ofs_super[3] != '1') return -1;
    if (ofs_super[4] != 1) return -1;

    ofs_total_blocks = rd32(ofs_super + 13);

    // битовая карта: 8 секторов
    for (int s = 0; s < 8; s++){
        if (ata_read_sector(OFS_BITMAP_LBA + s, ofs_bitmap + s * 512) != 0) return -1;
    }
    // таблица файлов: 16 секторов
    for (int s = 0; s < 16; s++){
        if (ata_read_sector(OFS_TABLE_LBA + s, ofs_table + s * 512) != 0) return -1;
    }
    ofs_ready = 1;
    return 0;
}

void ofs_list(void){
    if (!ofs_ready){ rus_print("ОФС не подключена\n"); return; }

    int count = 0;
    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        // имя на диске UTF-8 -> на экран CP866
        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);

        int len = 0;
        while (name_cp[len] != '\0') len++;
        print_string(name_cp);
        for (int pad = len; pad < 26; pad++) print_char(' ');  // ровная колонка

        print_uint(rd32(e + 48));
        rus_print(" байт\n");
        count++;
    }
    if (count == 0){
        rus_print("(пусто - файлов нет)\n");
    } else {
        print_uint(count);
        rus_print(" файл(ов), свободно: ");
        print_uint(ofs_free_blocks());
        rus_print(" бл.\n");
    }
}

int ofs_read(const char *name){
    if (!ofs_ready) return -1;

    static uint8_t buf[512];   // сектор данных

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(name_cp, name) != 0) continue;

        // файл найден: читаем блоками, печатаем посимвольно
        uint32_t size  = rd32(e + 48);
        uint32_t start = rd32(e + 52);
        uint32_t done  = 0;

        while (done < size){
            if (ata_read_sector(OFS_DATA_LBA + start + done / OFS_BLOCK_SIZE, buf) != 0) return -1;
            uint32_t n = size - done;
            if (n > OFS_BLOCK_SIZE) n = OFS_BLOCK_SIZE;
            for (uint32_t j = 0; j < n; j++)
                if (buf[j] != '\r') print_char((char)buf[j]);  /* CRLF: '\r' не печатаем,
                    иначе хвост строки затирает её начало (баг этапа 15) */
            done += n;
        }
        if (size == 0) rus_print("(файл пустой)\n");
        return (int)size;
    }
    return -1;   // файла с таким именем нет
}

/* Этап 10: загрузка файла-программы из ОФС в память.
   Читает все блоки файла подряд в load_addr (блок = сектор = 512 байт).
   Сама функция молчит - все сообщения на стороне команды запустить.
   Возвращает размер файла в байтах или минус:
   -1 не готова / файла нет / ошибка диска,
   -2 запись битая (старт+блоки за границей данных),
   -4 файл больше OFS_RUN_MAX - запускать нельзя */
int ofs_load(const char *name, uint32_t load_addr, uint32_t *out_size){
    if (!ofs_ready) return -1;

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(name_cp, name) != 0) continue;

        // файл найден: грузим блоки один за другим
        uint32_t size   = rd32(e + 48);
        uint32_t start  = rd32(e + 52);
        uint32_t blocks = (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
        if (out_size) *out_size = size;

        if (start >= ofs_total_blocks || start + blocks > ofs_total_blocks) return -2;
        if (size > OFS_RUN_MAX) return -4;

        for (uint32_t b = 0; b < blocks; b++){
            if (ata_read_sector(OFS_DATA_LBA + start + b,
                                (uint8_t*)(load_addr + b * OFS_BLOCK_SIZE)) != 0) return -1;
        }
        return (int)size;
    }
    return -1;   // файла с таким именем нет
}

/* Этап 12: чтение файла В БУФЕР (для программ через ABI и будущих нужд).
   Содержимое НЕ печатается. Копирует size байт, но не больше max -
   полные сектора читаются во временный буфер, лишнее не вылезает.
   Возвращает размер файла в байтах или минус:
   -1 не готова / файла нет / ошибка диска / buf NULL,
   -2 запись битая (старт+блоки за границей данных),
   -3 файл больше буфера (size > max) */
int ofs_read_buf(const char *name, char *buf, uint32_t max){
    if (!ofs_ready || buf == 0 || max == 0) return -1;

    static uint8_t sec[512];   // сектор данных

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(name_cp, name) != 0) continue;

        // файл найден: читаем блоками, копируем в буфер вызывающего
        uint32_t size  = rd32(e + 48);
        uint32_t start = rd32(e + 52);
        uint32_t done  = 0;
        if (size > max) return -3;
        if (start >= ofs_total_blocks ||
            start + (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE > ofs_total_blocks) return -2;

        while (done < size){
            if (ata_read_sector(OFS_DATA_LBA + start + done / OFS_BLOCK_SIZE, sec) != 0) return -1;
            uint32_t n = size - done;
            if (n > OFS_BLOCK_SIZE) n = OFS_BLOCK_SIZE;
            for (uint32_t j = 0; j < n; j++) buf[done + j] = (char)sec[j];
            done += n;
        }
        return (int)size;
    }
    return -1;   // файла с таким именем нет
}

uint32_t ofs_free_blocks(void){
    if (!ofs_ready) return 0;
    uint32_t free_n = 0;
    for (uint32_t b = 0; b < ofs_total_blocks; b++){
        if (!(ofs_bitmap[b >> 3] & (0x80 >> (b & 7)))) free_n++;
    }
    return free_n;
}

/* ===== запись, удаление, допись (этапы 2-4) ===== */

// аллокатор: найти подряд need свободных блоков (first-fit);
// возвращает номер первого блока или (uint32_t)-1, если места нет
static uint32_t ofs_alloc(uint32_t need){
    uint32_t run = 0;
    for (uint32_t b = 0; b < ofs_total_blocks; b++){
        if (ofs_bitmap[b >> 3] & (0x80 >> (b & 7))){ run = 0; continue; }
        run++;
        if (run == need) return b + 1 - need;
    }
    return (uint32_t)-1;
}

// пометить count блоков с start в ОЗУ: val=1 заняты, val=0 свободны
static void ofs_mark(uint32_t start, uint32_t count, int val){
    for (uint32_t b = start; b < start + count; b++){
        if (val) ofs_bitmap[b >> 3] |=  (0x80 >> (b & 7));
        else     ofs_bitmap[b >> 3] &= ~(0x80 >> (b & 7));
    }
}

// сбросить на диск сектора битовой карты, покрывающие [start, start+count)
// бит b лежит в байте b>>3, байт - в секторе с номером b>>12
static int ofs_bitmap_flush(uint32_t start, uint32_t count){
    uint32_t s0 = start >> 12;
    uint32_t s1 = (start + count - 1) >> 12;
    for (uint32_t s = s0; s <= s1; s++){
        if (ata_write_sector(OFS_BITMAP_LBA + s, ofs_bitmap + s * OFS_BLOCK_SIZE) != 0) return -1;
    }
    return 0;
}

// создать файл или перезаписать существующий.
// name - в CP866 (как с клавиатуры), text - содержимое байтами как есть
// (CP866 - так же его потом печатает читать/cat).
// возвращает размер или код ошибки (минус):
//   -1 ОФС не готова / таблица полна / нет места / ошибка диска
//   -2 имя не подходит (длиннее 47 байт UTF-8 или не сконвертировалось)
//   -3 пустое имя
int ofs_write(const char *name, const char *text){
    if (!ofs_ready) return -1;

    // имя: CP866 -> UTF-8. Буфер с запасом: 63 символа ввода * 3 байта
    char name_u8[224];
    int src_len = 0, chars;
    while (name[src_len] != '\0') src_len++;
    if (src_len == 0) return -3;
    chars = cp866_to_utf8_str(name, name_u8, (int)sizeof(name_u8));
    if (chars != src_len) return -2;

    int name_len = 0;
    while (name_u8[name_len] != '\0') name_len++;
    if (name_len > OFS_NAME_SIZE - 1) return -2;   // на диске 48 байт на имя

    uint32_t size = 0;
    while (text[size] != '\0') size++;
    uint32_t blocks = (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;

    // один проход по таблице: свободная запись + существующий файл с этим именем
    int free_idx = -1, same_idx = -1;
    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE){
            if (free_idx < 0) free_idx = i;
            continue;
        }
        char disk_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, disk_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(disk_cp, name) == 0) same_idx = i;
    }
    if (free_idx < 0 && same_idx < 0) return -1;   // таблица полна

    // при перезаписи освобождаем старые блоки ДО поиска нового места
    // (в ОЗУ; если места потом не найдём - пометим обратно)
    uint32_t old_start = 0, old_blocks = 0;
    if (same_idx >= 0){
        const uint8_t *e = ofs_table + same_idx * OFS_ENTRY_SIZE;
        old_start  = rd32(e + 52);
        old_blocks = (rd32(e + 48) + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
        ofs_mark(old_start, old_blocks, 0);
    }

    // место под новые данные
    uint32_t start = 0;
    if (blocks > 0){
        start = ofs_alloc(blocks);
        if (start == (uint32_t)-1){
            if (same_idx >= 0) ofs_mark(old_start, old_blocks, 1);
            return -1;
        }
        ofs_mark(start, blocks, 1);
    }

    // данные посекторно; последний неполный блок дополняем нулями
    static uint8_t sec[OFS_BLOCK_SIZE];
    for (uint32_t i = 0; i < blocks; i++){
        uint32_t n = size - i * OFS_BLOCK_SIZE;
        if (n > OFS_BLOCK_SIZE) n = OFS_BLOCK_SIZE;
        for (uint32_t j = 0; j < OFS_BLOCK_SIZE; j++)
            sec[j] = (j < n) ? (uint8_t)text[i * OFS_BLOCK_SIZE + j] : 0;
        if (ata_write_sector(OFS_DATA_LBA + start + i, sec) != 0) return -1;
    }

    // запись таблицы: имя UTF-8 (нулями до 48), размер, старт, флаг
    int idx = (same_idx >= 0) ? same_idx : free_idx;
    uint8_t *e = ofs_table + idx * OFS_ENTRY_SIZE;
    for (int j = 0; j < OFS_NAME_SIZE; j++)
        e[j] = (j < name_len) ? (uint8_t)name_u8[j] : 0;
    wr32(e + 48, size);
    wr32(e + 52, start);
    e[56] = OFS_FLAG_FILE;

    // на диск: сектор таблицы с этой записью + тронутые сектора битмапа
    int tsec = (idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
    if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0) return -1;

    uint32_t bmin = start, bmax = start + blocks;
    if (old_blocks > 0){
        if (old_start < bmin) bmin = old_start;
        if (old_start + old_blocks > bmax) bmax = old_start + old_blocks;
    }
    if (bmax > bmin){
        if (ofs_bitmap_flush(bmin, bmax - bmin) != 0) return -1;
    }
    return (int)size;
}

// удалить файл по имени. name - в CP866 (как с клавиатуры).
// Порядок записи на диск: СНАЧАЛА таблица (файл исчезает), ПОТОМ битмап.
// Если питание пропадёт между ними - место останется помеченным занятым
// (утечка места), но чужие файлы не пострадают; обратный порядок дал бы
// запись, указывающую на уже свободные блоки - это хуже.
// возвращает размер удалённого файла или -1 (не готова / не найден)
int ofs_delete(const char *name){
    if (!ofs_ready) return -1;

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(name_cp, name) != 0) continue;

        uint32_t size    = rd32(e + 48);
        uint32_t start   = rd32(e + 52);
        uint32_t nblocks = (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;

        // 1) убрать запись из таблицы (ОЗУ + сектор на диске)
        for (int j = 0; j < OFS_ENTRY_SIZE; j++) e[j] = 0;
        int tsec = (i * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
        if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0) return -1;

        // 2) освободить блоки (ОЗУ + тронутые сектора битмапа на диск)
        if (nblocks > 0){
            ofs_mark(start, nblocks, 0);
            if (ofs_bitmap_flush(start, nblocks) != 0) return -1;
        }
        return (int)size;
    }
    return -1;
}

// дописать текст в конец файла; если файла нет - создать (удобно для логов).
// appended (если не NULL) - сколько байт дописано именно сейчас.
// возвращает новый размер файла или минус:
//   -1 ОФС не готова / нет места / ошибка диска
//   -2/-3 - только при создании файла (коды ofs_write)
// Три пути:
//   1) всё влезает в последний частичный блок - read-modify-write одного сектора
//   2) блоки сразу за хвостом свободны - расширяем на месте
//   3) иначе переносим файл целиком на новое место (аллокатор ищет цельный ряд)
// Пустой файл (0 блоков) идёт только путём 3: его start ненадёжен, блок мог
// уже уйти другому файлу (нулевые файлы биты в битмапе не занимают).
int ofs_append(const char *name, const char *text, int *appended){
    if (!ofs_ready) return -1;
    if (appended) *appended = 0;

    uint32_t add_len = 0;
    while (text[add_len] != '\0') add_len++;

    int idx = -1;
    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;
        char disk_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, disk_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(disk_cp, name) == 0){ idx = i; break; }
    }

    // файла нет - обычная запись (там проверятся имя и место)
    if (idx < 0){
        int res = ofs_write(name, text);
        if (res >= 0 && appended) *appended = res;
        return res;
    }

    uint8_t *e = ofs_table + idx * OFS_ENTRY_SIZE;
    uint32_t old_size   = rd32(e + 48);
    uint32_t old_start  = rd32(e + 52);
    uint32_t old_blocks = (old_size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
    uint32_t new_size   = old_size + add_len;
    uint32_t new_blocks = (new_size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;

    if (add_len == 0) return (int)old_size;   // нечего дописывать

    static uint8_t sec[OFS_BLOCK_SIZE];

    /* путь 1: допись в пределах последнего блока (частичный хвост есть всегда,
       иначе new_blocks был бы больше) */
    if (new_blocks == old_blocks){
        uint32_t off = old_size - (old_blocks - 1) * OFS_BLOCK_SIZE;
        if (ata_read_sector(OFS_DATA_LBA + old_start + old_blocks - 1, sec) != 0) return -1;
        for (uint32_t j = 0; j < add_len; j++) sec[off + j] = (uint8_t)text[j];
        if (ata_write_sector(OFS_DATA_LBA + old_start + old_blocks - 1, sec) != 0) return -1;
        wr32(e + 48, new_size);
        int tsec = (idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
        if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0) return -1;
        if (appended) *appended = (int)add_len;
        return (int)new_size;
    }

    /* путь 2: расширяем на месте, если нужные блоки сразу за хвостом свободны
       и не выходят за пределы области данных */
    if (old_blocks > 0 && old_start + new_blocks <= ofs_total_blocks){
        int fits = 1;
        for (uint32_t b = old_start + old_blocks; b < old_start + new_blocks; b++)
            if (ofs_bitmap[b >> 3] & (0x80 >> (b & 7))){ fits = 0; break; }
        if (fits){
            // дозапись в частичный хвост (если хвост ровный - его нет)
            uint32_t off = old_size - (old_blocks - 1) * OFS_BLOCK_SIZE;
            if (off < OFS_BLOCK_SIZE){
                if (ata_read_sector(OFS_DATA_LBA + old_start + old_blocks - 1, sec) != 0) return -1;
                for (uint32_t j = 0; off + j < OFS_BLOCK_SIZE && j < add_len; j++)
                    sec[off + j] = (uint8_t)text[j];
                if (ata_write_sector(OFS_DATA_LBA + old_start + old_blocks - 1, sec) != 0) return -1;
            }
            // новые полные блоки с байта t0 (граница блока)
            uint32_t t0 = old_blocks * OFS_BLOCK_SIZE - old_size;
            for (uint32_t i = old_blocks; i < new_blocks; i++){
                uint32_t base = t0 + (i - old_blocks) * OFS_BLOCK_SIZE;
                for (uint32_t j = 0; j < OFS_BLOCK_SIZE; j++){
                    uint32_t ti = base + j;
                    sec[j] = (ti < add_len) ? (uint8_t)text[ti] : 0;
                }
                if (ata_write_sector(OFS_DATA_LBA + old_start + i, sec) != 0) return -1;
            }
            wr32(e + 48, new_size);
            int tsec = (idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
            if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0) return -1;
            ofs_mark(old_start + old_blocks, new_blocks - old_blocks, 1);
            if (ofs_bitmap_flush(old_start + old_blocks, new_blocks - old_blocks) != 0) return -1;
            if (appended) *appended = (int)add_len;
            return (int)new_size;
        }
    }

    /* путь 3: перенос на новое место. Старые блоки всё ещё заняты в битмапе,
       поэтому аллокатор не вернёт их пересечение со старым местом. */
    uint32_t start = 0;
    if (new_blocks > 0){
        start = ofs_alloc(new_blocks);
        if (start == (uint32_t)-1) return -1;
        ofs_mark(start, new_blocks, 1);
    }

    // перенос старых данных посекторно
    for (uint32_t i = 0; i < old_blocks; i++){
        if (ata_read_sector(OFS_DATA_LBA + old_start + i, sec) != 0){
            ofs_mark(start, new_blocks, 0); return -1;
        }
        if (ata_write_sector(OFS_DATA_LBA + start + i, sec) != 0){
            ofs_mark(start, new_blocks, 0); return -1;
        }
    }

    // допись нового текста с позиции old_size (частичный хвост + новые блоки)
    {
        uint32_t pos = old_size;
        while (pos < new_size){
            uint32_t bi  = pos / OFS_BLOCK_SIZE;
            uint32_t off = pos % OFS_BLOCK_SIZE;
            if (bi < old_blocks){
                if (ata_read_sector(OFS_DATA_LBA + start + bi, sec) != 0){
                    ofs_mark(start, new_blocks, 0); return -1;
                }
            } else {
                for (uint32_t j = 0; j < OFS_BLOCK_SIZE; j++) sec[j] = 0;
            }
            uint32_t chunk = OFS_BLOCK_SIZE - off;
            if (chunk > new_size - pos) chunk = new_size - pos;
            for (uint32_t j = 0; j < chunk; j++)
                sec[off + j] = (uint8_t)text[pos - old_size + j];
            for (uint32_t j = off + chunk; j < OFS_BLOCK_SIZE; j++) sec[j] = 0;
            if (ata_write_sector(OFS_DATA_LBA + start + bi, sec) != 0){
                ofs_mark(start, new_blocks, 0); return -1;
            }
            pos += chunk;
        }
    }

    // таблица: новый старт и размер (при сбое - откат новых блоков в ОЗУ,
    // на диске таблица не менялась, старое место осталось помеченным)
    wr32(e + 48, new_size);
    wr32(e + 52, start);
    int tsec = (idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
    if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0){
        ofs_mark(start, new_blocks, 0);
        return -1;
    }

    // битмап: новые заняты, старые свободны, сброс охвата разом
    if (old_blocks > 0) ofs_mark(old_start, old_blocks, 0);
    {
        uint32_t bmin = start, bmax = start + new_blocks;
        if (old_blocks > 0){
            if (old_start < bmin) bmin = old_start;
            if (old_start + old_blocks > bmax) bmax = old_start + old_blocks;
        }
        if (bmax > bmin && ofs_bitmap_flush(bmin, bmax - bmin) != 0) return -1;
    }
    if (appended) *appended = (int)add_len;
    return (int)new_size;
}

// информация о файле (этап 5): размер, стартовый блок, сколько блоков занято.
// name - в CP866 (как с клавиатуры). Выходные параметры могут быть NULL.
// возвращает 0 и заполняет выходные параметры, -1 если ОФС не готова
// или файла с таким именем нет
int ofs_info(const char *name, uint32_t *size, uint32_t *start, uint32_t *nblocks){
    if (!ofs_ready) return -1;

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;

        char disk_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, disk_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(disk_cp, name) != 0) continue;

        uint32_t sz = rd32(e + 48);
        if (size)    *size    = sz;
        if (start)   *start   = rd32(e + 52);
        if (nblocks) *nblocks = (sz + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
        return 0;
    }
    return -1;
}

// сводка по ОФС (этап 5): всего блоков данных, занято, файлов.
// Не готова - вернёт нули (кроме total: он известен только при готовности,
// поэтому при !ready всё 0).
void ofs_stats(uint32_t *total, uint32_t *used, uint32_t *files){
    uint32_t t = 0, u = 0, f = 0;
    if (ofs_ready){
        t = ofs_total_blocks;
        for (uint32_t b = 0; b < t; b++)
            if (ofs_bitmap[b >> 3] & (0x80 >> (b & 7))) u++;
        for (int i = 0; i < OFS_TABLE_ENTRIES; i++)
            if (ofs_table[i * OFS_ENTRY_SIZE + 56] == OFS_FLAG_FILE) f++;
    }
    if (total) *total = t;
    if (used)  *used  = u;
    if (files) *files = f;
}

/* ===== копирование и переименование (этап 6) ===== */
// найти запись файла по имени (CP866); индекс в таблице или -1
static int ofs_find(const char *name){
    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;
        char disk_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, disk_cp, OFS_NAME_SIZE);
        if (ofs_strcmp(disk_cp, name) == 0) return i;
    }
    return -1;
}

// переименовать: на диске меняется только имя в таблице.
// порядок тот же принцип, что в удалении: одна запись = один сектор таблицы
int ofs_rename(const char *oldname, const char *newname){
    if (!ofs_ready) return -1;
    // новое имя: CP866 -> UTF-8 и проверки (как в ofs_write)
    char name_u8[224];
    int src_len = 0;
    while (newname[src_len] != '\0') src_len++;
    if (src_len == 0) return -3;
    if (cp866_to_utf8_str(newname, name_u8, (int)sizeof(name_u8)) != src_len) return -2;
    int name_len = 0;
    while (name_u8[name_len] != '\0') name_len++;
    if (name_len > OFS_NAME_SIZE - 1) return -2;
    int idx = ofs_find(oldname);
    if (idx < 0) return -4;                    // старого файла нет
    int busy = ofs_find(newname);
    if (busy >= 0 && busy != idx) return -5;   // имя занято чужим файлом
    if (busy == idx) return 0;                 // то же имя - делать нечего
    uint8_t *e = ofs_table + idx * OFS_ENTRY_SIZE;
    // переписываем только имя (первые 48 байт), размер/старт/флаг остаются
    for (int j = 0; j < OFS_NAME_SIZE; j++)
        e[j] = (j < name_len) ? (uint8_t)name_u8[j] : 0;
    int tsec = (idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
    if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0)
        return -1;
    return 0;
}
// скопировать файл: место под копию ищет аллокатор, данные переписываем
// сектор за сектором. Порядок на диске как в ofs_write:
// данные -> таблица (копия появляется) -> битмап; сбой между шагами
// не портит чужие файлы
int ofs_copy(const char *oldname, const char *newname){
    if (!ofs_ready) return -1;
    // имя копии - те же проверки, что в ofs_rename
    char name_u8[224];
    int src_len = 0;
    while (newname[src_len] != '\0') src_len++;
    if (src_len == 0) return -3;
    if (cp866_to_utf8_str(newname, name_u8, (int)sizeof(name_u8)) != src_len) return -2;
    int name_len = 0;
    while (name_u8[name_len] != '\0') name_len++;
    if (name_len > OFS_NAME_SIZE - 1) return -2;
    int src = ofs_find(oldname);
    if (src < 0) return -4;
    if (ofs_find(newname) >= 0) return -5;
    const uint8_t *se = ofs_table + src * OFS_ENTRY_SIZE;
    uint32_t size   = rd32(se + 48);
    uint32_t start  = rd32(se + 52);
    uint32_t blocks = (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
    int free_idx = -1;
    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        if (ofs_table[i * OFS_ENTRY_SIZE + 56] != OFS_FLAG_FILE){ free_idx = i; break; }
    }
    if (free_idx < 0) return -1;               // таблица полна
    uint32_t dst = 0;
    if (blocks > 0){
        dst = ofs_alloc(blocks);
        if (dst == (uint32_t)-1) return -1;    // нет места
        ofs_mark(dst, blocks, 1);
    }
    // само копирование: сектор у источника -> сектор приёмника
    static uint8_t sec[OFS_BLOCK_SIZE];
    for (uint32_t i = 0; i < blocks; i++){
        if (ata_read_sector(OFS_DATA_LBA + start + i, sec) != 0) return -1;
        if (ata_write_sector(OFS_DATA_LBA + dst + i, sec) != 0) return -1;
    }
    // запись таблицы для копии
    uint8_t *de = ofs_table + free_idx * OFS_ENTRY_SIZE;
    for (int j = 0; j < OFS_NAME_SIZE; j++)
        de[j] = (j < name_len) ? (uint8_t)name_u8[j] : 0;
    wr32(de + 48, size);
    wr32(de + 52, dst);
    de[56] = OFS_FLAG_FILE;
    int tsec = (free_idx * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
    if (ata_write_sector(OFS_TABLE_LBA + tsec, ofs_table + tsec * OFS_BLOCK_SIZE) != 0)
        return -1;
    if (blocks > 0){
        if (ofs_bitmap_flush(dst, blocks) != 0) return -1;
    }
    return (int)size;
}

/* ===== проверка и исправление (этапы 7-8, fsck) ===== */
// общая сверка битмапа с таблицей. fix = 0 - только отчёт (команда проверить),
// fix = 1 - сразу чинить безопасное: потерянные блоки освобождаются,
// мусорные записи освобождаются, заявленные файлом свободные блоки
// принимаются в битмап. Двойные блоки и записи за границей данных
// автоматически не правятся: за файлами могут стоять настоящие данные,
// выбирать «чью» копию оставить должен человек.
// Возвращает: fix=0 - число найденных проблем; fix=1 - число оставшихся.
// fixed_out (может быть NULL) получает число исправленных проблем.
static int ofs_audit(int fix, uint32_t *fixed_out){
    if (!ofs_ready) return -1;

    static uint8_t claimed[8 * OFS_BLOCK_SIZE];  // блоки, заявленные файлами
    for (uint32_t i = 0; i < 8 * OFS_BLOCK_SIZE; i++) claimed[i] = 0;

    int files = 0, broken = 0, doubled = 0, garbage = 0;
    uint32_t lost_blocks = 0;
    uint32_t fixed_lost = 0, fixed_broken = 0, fixed_garbage = 0;

    for (int i = 0; i < OFS_TABLE_ENTRIES; i++){
        const uint8_t *e = ofs_table + i * OFS_ENTRY_SIZE;
        if (e[56] != OFS_FLAG_FILE) continue;
        files++;
        if (e[0] == 0){   // флаг занят, а имени нет
            rus_print("  мусорная запись: флаг занят, имени нет (запись ");
            print_uint((unsigned int)i);
            print_string(")\n");
            garbage++;
            if (fix){
                uint8_t *ew = ofs_table + i * OFS_ENTRY_SIZE;
                ew[56] = 0;   // освобождаем запись
                int tsec = (i * OFS_ENTRY_SIZE) / OFS_BLOCK_SIZE;
                ata_write_sector(OFS_TABLE_LBA + tsec,
                                 ofs_table + tsec * OFS_BLOCK_SIZE);
                rus_print("    исправлено: запись освобождена\n");
                fixed_garbage++;
            }
            continue;
        }
        char name_cp[OFS_NAME_SIZE];
        utf8_to_cp866_str((const char*)e, name_cp, OFS_NAME_SIZE);
        uint32_t size   = rd32(e + 48);
        uint32_t start  = rd32(e + 52);
        uint32_t blocks = (size + OFS_BLOCK_SIZE - 1) / OFS_BLOCK_SIZE;
        int entry_bad = 0, oob = 0, adopted = 0, refused = 0;
        for (uint32_t b = start; b < start + blocks; b++){
            if (b >= ofs_total_blocks){
                rus_print("  за границей данных: ");
                print_string(name_cp);
                rus_print(" блок ");
                print_uint((unsigned int)b);
                print_string("\n");
                entry_bad = 1;
                oob = 1;
                break;
            }
            if (!(ofs_bitmap[b >> 3] & (0x80 >> (b & 7)))){
                rus_print("  битмап свободен, а файл занял: ");
                print_string(name_cp);
                rus_print(" блок ");
                print_uint((unsigned int)b);
                print_string("\n");
                entry_bad = 1;
                if (fix){
                    if (claimed[b >> 3] & (0x80 >> (b & 7))){
                        // блок уже заявлен другим файлом - это тоже двойное
                        // использование, автоматически не разруливается
                        rus_print("    не исправляется: блок заявлен и другим файлом\n");
                        refused = 1;
                    } else {
                        ofs_bitmap[b >> 3] |= (0x80 >> (b & 7));
                        // заявку отмечаем и в claimed, иначе проход 2 (потерянные)
                        // не увидит владельца и освободит то, что мы вернули
                        claimed[b >> 3] |= (0x80 >> (b & 7));
                        adopted++;
                        rus_print("    исправлено: блок принят в битмап\n");
                    }
                }
                continue;
            }
            if (claimed[b >> 3] & (0x80 >> (b & 7))){
                rus_print("  блок у двух файлов: ");
                print_string(name_cp);
                rus_print(" блок ");
                print_uint((unsigned int)b);
                print_string("\n");
                doubled++;
                continue;
            }
            claimed[b >> 3] |= (0x80 >> (b & 7));
        }
        if (fix && adopted > 0)
            ofs_bitmap_flush(start, blocks);
        if (entry_bad){
            broken++;
            if (fix && !oob && !refused) fixed_broken++;
        }
    }

    // проход 2: битмап занят, но файлы это место не заявили -> потеряно
    int in_run = 0;
    uint32_t run_start = 0;
    for (uint32_t b = 0; b < ofs_total_blocks; b++){
        int busy = (ofs_bitmap[b >> 3] & (0x80 >> (b & 7))) != 0;
        int cl   = (claimed[b >> 3] & (0x80 >> (b & 7))) != 0;
        if (busy && !cl){
            if (!in_run){ in_run = 1; run_start = b; }
            lost_blocks++;
        } else if (in_run){
            rus_print("  потеряно: блоки ");
            print_uint((unsigned int)run_start);
            if (b > run_start + 1){
                rus_print("-");
                print_uint((unsigned int)(b - 1));
            }
            print_string("\n");
            if (fix){
                for (uint32_t c = run_start; c < b; c++)
                    ofs_bitmap[c >> 3] &= ~(0x80 >> (c & 7));
                ofs_bitmap_flush(run_start, b - run_start);
                rus_print("    исправлено: блоки освобождены\n");
                fixed_lost += b - run_start;
            }
            in_run = 0;
        }
    }
    if (in_run){   // серия дошла до конца области данных
        rus_print("  потеряно: блоки ");
        print_uint((unsigned int)run_start);
        if (ofs_total_blocks > run_start + 1){
            rus_print("-");
            print_uint((unsigned int)(ofs_total_blocks - 1));
        }
        print_string("\n");
        if (fix){
            for (uint32_t c = run_start; c < ofs_total_blocks; c++)
                ofs_bitmap[c >> 3] &= ~(0x80 >> (c & 7));
            ofs_bitmap_flush(run_start, ofs_total_blocks - run_start);
            rus_print("    исправлено: блоки освобождены\n");
            fixed_lost += ofs_total_blocks - run_start;
        }
    }

    if (fixed_out) *fixed_out = fixed_lost + (uint32_t)fixed_broken + fixed_garbage;
    if (!fix){
        rus_print("итог: файлов ");
        print_uint((unsigned int)files);
        rus_print(", потеряно блоков ");
        print_uint((unsigned int)lost_blocks);
        rus_print(", битых записей ");
        print_uint((unsigned int)broken);
        rus_print(", двойных блоков ");
        print_uint((unsigned int)doubled);
        rus_print(", мусорных записей ");
        print_uint((unsigned int)garbage);
        print_string("\n");
        return (int)(lost_blocks + (uint32_t)broken + (uint32_t)doubled + (uint32_t)garbage);
    }
    return (int)((lost_blocks - fixed_lost) + (uint32_t)(broken - fixed_broken)
                 + (uint32_t)doubled + (garbage - fixed_garbage));
}

// проверить: только отчёт (этап 7)
int ofs_check(void){
    return ofs_audit(0, 0);
}

// исправить: чинит безопасное, возвращает число оставшихся проблем (этап 8)
int ofs_repair(uint32_t *fixed){
    return ofs_audit(1, fixed);
}