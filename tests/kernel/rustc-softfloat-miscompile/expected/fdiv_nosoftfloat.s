	.file	"fpdiv3.ll"
	.text
	.globl	fdiv                            # -- Begin function fdiv
	.p2align	4
	.type	fdiv,@function
fdiv:                                   # @fdiv
# %bb.0:
	divsd	%xmm1, %xmm0
	retq
.Lfunc_end0:
	.size	fdiv, .Lfunc_end0-fdiv
                                        # -- End function
	.section	".note.GNU-stack","",@progbits
	.addrsig
