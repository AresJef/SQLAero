#include <Python.h>
#include <stdint.h>

/* The attached Rust caller holds a verified int or int subclass. */
int64_t sqlaero_long_as_i64(PyObject *source, int *overflow)
{
#if defined(PyUnstable_Long_IsCompact) && defined(PyUnstable_Long_CompactValue)
    const PyLongObject *value = (const PyLongObject *)source;
    if (PyUnstable_Long_IsCompact(value)) {
        *overflow = 0;
        return (int64_t)PyUnstable_Long_CompactValue(value);
    }
#endif
    return (int64_t)PyLong_AsLongLongAndOverflow(source, overflow);
}
