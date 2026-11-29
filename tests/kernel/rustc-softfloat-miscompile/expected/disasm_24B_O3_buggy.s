	.file	"c24.ll"
	.text
	.globl	copy24                          # -- Begin function copy24
	.p2align	4
	.type	copy24,@function
copy24:                                 # @copy24
# %bb.0:
	movzbl	14(%rdi), %eax
	movb	%al, 14(%rsi)
	movzbl	12(%rdi), %eax
	movb	%al, 12(%rsi)
	movzbl	10(%rdi), %eax
	movb	%al, 10(%rsi)
	movzbl	8(%rdi), %eax
	movb	%al, 8(%rsi)
	movzbl	6(%rdi), %eax
	movb	%al, 6(%rsi)
	movzbl	4(%rdi), %eax
	movb	%al, 4(%rsi)
	movzbl	(%rdi), %eax
	movzbl	2(%rdi), %ecx
	movb	%cl, 2(%rsi)
	movb	%al, (%rsi)
	movq	16(%rdi), %rax
	movq	%rax, 16(%rsi)
	retq
.Lfunc_end0:
	.size	copy24, .Lfunc_end0-copy24
                                        # -- End function
	.section	".note.GNU-stack","",@progbits
	.addrsig
