static int g_nodelete_counter = 0;

int nodelete_bump(int delta)
{
    g_nodelete_counter += delta;
    return g_nodelete_counter;
}

int nodelete_get(void)
{
    return g_nodelete_counter;
}
