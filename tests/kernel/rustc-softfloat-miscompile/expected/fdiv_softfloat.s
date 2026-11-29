	.file	"fpdiv.ll"
	.text
	.globl	fdiv                            # -- Begin function fdiv
	.p2align	4
	.type	fdiv,@function
fdiv:                                   # @fdiv
# %bb.0:
	pushq	%rax
	callq	__divdf3@PLT
	popq	%rcx
	retq
.Lfunc_end0:
	.size	fdiv, .Lfunc_end0-fdiv
                                        # -- End function
	.section	".note.GNU-stack","",@progbits
	.addrsig
