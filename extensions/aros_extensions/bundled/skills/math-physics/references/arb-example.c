#include <flint/arb.h>

int main(void)
{
    arb_t x, square;
    arb_init(x);
    arb_init(square);
    arb_set_ui(x, 2);
    arb_sqrt(x, x, 128);
    arb_mul(square, x, x, 128);
    int contains_two = arb_contains_si(square, 2);
    arb_printn(x, 35, 0);
    flint_printf("\nSquared ball contains 2: %d\n", contains_two);
    arb_clear(square);
    arb_clear(x);
    flint_cleanup();
    return contains_two ? 0 : 1;
}
