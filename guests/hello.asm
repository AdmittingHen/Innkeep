; SPDX-License-Identifier: GPL-2.0-or-later
;
; OpenBox test guest: 16-bit real mode, loaded at 0000:1000.
; Prints a banner over the COM1 serial port, does some arithmetic,
; checks the answer and reports pass (0) or fail (1) to the exit device.
;
; Build:  nasm -f bin -o hello.bin hello.asm

bits 16
org 0x1000

COM1      equ 0x3F8
EXIT_PORT equ 0x504

start:
    cli
    xor  ax, ax
    mov  ds, ax
    mov  es, ax

    ; 8N1, divisor 1 (115200 baud). Real UARTs need this; ours accepts it.
    mov  dx, COM1 + 3
    mov  al, 0x80
    out  dx, al
    mov  dx, COM1
    mov  al, 1
    out  dx, al
    mov  dx, COM1 + 1
    xor  al, al
    out  dx, al
    mov  dx, COM1 + 3
    mov  al, 0x03
    out  dx, al

    mov  si, banner
    call puts

    ; sum = 1 + 2 + ... + 100
    xor  ax, ax
    mov  cx, 100
.sum:
    add  ax, cx
    loop .sum
    mov  bx, ax

    mov  si, sum_label
    call puts
    mov  ax, bx
    call put_decimal
    mov  si, crlf
    call puts

    cmp  bx, 5050
    jne  .fail
    mov  si, pass_msg
    call puts
    xor  al, al
    jmp  .exit
.fail:
    mov  si, fail_msg
    call puts
    mov  al, 1
.exit:
    mov  dx, EXIT_PORT
    out  dx, al
.halt:
    hlt
    jmp  .halt

; puts: print the NUL-terminated string at DS:SI.
puts:
    push ax
.next:
    lodsb
    test al, al
    jz   .done
    call putc
    jmp  .next
.done:
    pop  ax
    ret

; putc: print AL, waiting until the transmitter is ready.
putc:
    push dx
    push ax
    mov  dx, COM1 + 5
.wait:
    in   al, dx
    test al, 0x20
    jz   .wait
    pop  ax
    mov  dx, COM1
    out  dx, al
    pop  dx
    ret

; put_decimal: print AX as an unsigned decimal number.
put_decimal:
    push ax
    push bx
    push cx
    push dx
    mov  bx, 10
    xor  cx, cx
.divide:
    xor  dx, dx
    div  bx
    push dx
    inc  cx
    test ax, ax
    jnz  .divide
.print:
    pop  ax
    add  al, '0'
    call putc
    loop .print
    pop  dx
    pop  cx
    pop  bx
    pop  ax
    ret

banner    db "Hello from an OpenBox guest!", 13, 10, 0
sum_label db "sum(1..100) = ", 0
crlf      db 13, 10, 0
pass_msg  db "self-test passed", 13, 10, 0
fail_msg  db "self-test FAILED", 13, 10, 0
