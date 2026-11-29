	.file	"c24_nosse.ll"
	.text
	.globl	copy24                          # -- Begin function copy24
	.p2align	4
	.type	copy24,@function
copy24:                                 # @copy24
# %bb.0:
	movq	16(%rdi), %rax
	movq	%rax, 16(%rsi)
	movq	(%rdi), %rax
	movq	8(%rdi), %rcx
	movq	%rcx, 8(%rsi)
	movq	%rax, (%rsi)
	retq
.Lfunc_end0:
	.size	copy24, .Lfunc_end0-copy24
                                        # -- End function
	.section	".note.GNU-stack","",@progbits
	.addrsig
