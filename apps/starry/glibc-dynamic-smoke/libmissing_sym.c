extern int definitely_missing_runtime_symbol(void);

int call_missing_symbol(void)
{
    return definitely_missing_runtime_symbol();
}
