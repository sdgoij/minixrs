/* Link the AP trampoline at physical 0x8000 so every absolute address in the
   blob is already correct for its runtime address. The BSP copies the raw
   binary there and a SIPI starts the AP at CS = 0x0800, IP = 0. */
ENTRY(ap_tramp_start)

SECTIONS
{
    . = 0x8000;

    .text : {
        *(.text*)
    }
}
