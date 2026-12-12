/* Narrow attached-Python ownership boundary for immutable integer storage.
 * CPython >=3.14 provides this API; the pinned upstream compatibility header
 * supplies the same contract on 3.12/3.13. Rust never duplicates PyLong layout.
 */
#include "pythoncapi_compat.h"

typedef struct {
    void *handle;
    const unsigned char *digits;
    size_t count;
    int64_t compact;
    uint8_t bits;
    uint8_t width;
    int8_t order;
    int8_t endian;
    uint8_t negative;
} SqlaeroLongView;

/* Measure the export token's required alignment even when the compiler
 * defaults to pre-C11 mode. */
typedef struct {
    unsigned char leading;
    PyLongExport token;
} SqlaeroLongExportAlignment;

int64_t sqlaero_long_as_i64(PyObject *source, int *overflow)
{
#if defined(PyUnstable_Long_IsCompact) && defined(PyUnstable_Long_CompactValue)
    /* The caller already holds an actual Python int or int subclass. */
    const PyLongObject *value = (const PyLongObject *)source;
    if (PyUnstable_Long_IsCompact(value)) {
        *overflow = 0;
        return (int64_t)PyUnstable_Long_CompactValue(value);
    }
#endif
    return (int64_t)PyLong_AsLongLongAndOverflow(source, overflow);
}

static int export_long(PyObject *source, SqlaeroLongView *view, PyLongExport *exported)
{
    if (PyLong_Export(source, exported) < 0) {
        return -1;
    }
    const PyLongLayout *layout = PyLong_GetNativeLayout();
    view->handle = exported;
    view->digits = exported->digits;
    /* Only the documented branch's fields are initialized by CPython. */
    if (exported->digits == NULL) {
        view->count = 0;
        view->compact = exported->value;
        view->negative = 0;
    }
    else {
        view->count = (size_t)exported->ndigits;
        view->compact = 0;
        view->negative = exported->negative;
    }
    view->bits = layout->bits_per_digit;
    view->width = layout->digit_size;
    view->order = layout->digits_order;
    view->endian = layout->digit_endianness;
    return 0;
}

int sqlaero_long_open(PyObject *source, SqlaeroLongView *view, void *storage)
{
    /* Matches Rust's ExportStorage. The stack caller keeps its token at a
     * fixed address from PyLong_Export through PyLong_FreeExport. */
    Py_BUILD_ASSERT(sizeof(PyLongExport) <= 48);
    Py_BUILD_ASSERT(offsetof(SqlaeroLongExportAlignment, token) <= 8);
    if (storage != NULL) {
        return export_long(source, view, storage);
    }
    PyLongExport *exported = PyMem_Malloc(sizeof(*exported));
    if (exported == NULL) {
        PyErr_NoMemory();
        return -1;
    }
    int result = export_long(source, view, exported);
    if (result < 0) {
        PyMem_Free(exported);
    }
    return result;
}

void sqlaero_long_close(void *handle, int heap)
{
    PyLongExport *exported = handle;
    PyLong_FreeExport(exported);
    if (heap) {
        PyMem_Free(exported);
    }
}

/* Acquire the next live entry before the caller releases its previous entry.
 * In a free-threaded build the borrowed pointers never leave the lock scope.
 */
int sqlaero_dict_next(
    PyObject *dict, Py_ssize_t length, Py_ssize_t *position,
    PyObject **key, PyObject **value)
{
    int result;
    PyObject *borrowed_key;
    PyObject *borrowed_value;
#ifdef Py_GIL_DISABLED
    Py_BEGIN_CRITICAL_SECTION(dict);
#endif
    if (PyDict_GET_SIZE(dict) != length) {
        result = -1;
    }
    else {
        result = PyDict_Next(dict, position, &borrowed_key, &borrowed_value);
        if (result != 0) {
            *key = Py_NewRef(borrowed_key);
            *value = Py_NewRef(borrowed_value);
        }
    }
#ifdef Py_GIL_DISABLED
    Py_END_CRITICAL_SECTION();
#endif
    return result;
}

/* The caller holds an actual, immutable Python str. */
int sqlaero_unicode_is_ascii(PyObject *source)
{
    return PyUnicode_IS_ASCII(source);
}

/* The caller initializes both outputs to zero. A nonnegative return gives
 * the UTF-8 byte length when data is set. Otherwise conversion is deferred
 * until after the caller charges checkpoint_length source codepoints.
 * At most 63 codepoints lie below control::bytes' 256-byte checkpoint.
 * Return -1 for multi-window input or -2 with a pending CPython exception.
 */
Py_ssize_t sqlaero_unicode_window(
    PyObject *source, Py_ssize_t limit, const char **data,
    Py_ssize_t *checkpoint_length)
{
    Py_ssize_t length = PyUnicode_GET_LENGTH(source);
    if (length >= 64) {
        if (length > limit) {
            return -1;
        }
        *checkpoint_length = length;
        if (!PyUnicode_IS_ASCII(source)) {
            return length;
        }
        *data = (const char *)PyUnicode_1BYTE_DATA(source);
        return length;
    }
    if (PyUnicode_IS_ASCII(source)) {
        *data = (const char *)PyUnicode_1BYTE_DATA(source);
        return length;
    }
    *data = PyUnicode_AsUTF8AndSize(source, &length);
    return *data != NULL ? length : -2;
}

/* Compare against the interpreter's actual sys dictionary, even if the
 * public sys module entry is a substitute. Both arguments are owned by
 * the attached caller. Return -1 with the original exception on failure. */
int sqlaero_sys_attr_is(PyObject *name, PyObject *expected)
{
#if defined(Py_GIL_DISABLED) && PY_VERSION_HEX < 0x030F0000
    /* The compatibility getter promotes a borrowed PySys_GetObject result.
     * On free-threaded 3.14 a concurrent replacement can invalidate it before
     * promotion. Compare addresses only, without touching the borrowed object. */
    const char *key = PyUnicode_AsUTF8(name);
    if (key == NULL) {
        return -1;
    }
    PyObject *borrowed = PySys_GetObject(key);
    if (borrowed == NULL && PyErr_Occurred()) {
        return -1;
    }
    return borrowed == expected;
#else
    PyObject *value = NULL;
    int res = PySys_GetOptionalAttr(name, &value);
    if (res <= 0) {
        return res;
    }
    /* Both the native getter and the GIL compatibility path transfer
     * exactly one strong reference on success, including a mismatch. */
    int matches = value == expected;
    Py_DECREF(value);
    return matches;
#endif
}
