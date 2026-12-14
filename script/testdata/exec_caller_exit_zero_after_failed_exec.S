.section .text
.globl _start
_start:
    li a0, 1
    li a1, 3
    li a2, 0
    li a3, 0
    li a4, 0
    li a5, 0
    li a7, 2043
    ecall
    li a0, 0
    li a7, 93
    ecall
