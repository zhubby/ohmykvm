import { forwardRef } from 'react'
import type { ButtonHTMLAttributes } from 'react'
import { cva, type VariantProps } from 'class-variance-authority'
import { cn } from '../../lib/utils'

const buttonVariants = cva(
  'ui-button inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md border border-transparent text-sm font-semibold transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#57f3e7] focus-visible:ring-offset-2 focus-visible:ring-offset-[#070b0e] disabled:pointer-events-none disabled:opacity-40',
  {
    variants: {
      variant: {
        default: 'bg-[#57f3e7] text-[#071114] hover:bg-[#a4fff5] active:bg-[#35dace]',
        secondary: 'border-[#344853] bg-[#1a2a33] text-[#f5f9fb] hover:border-[#627a88] hover:bg-[#263c48]',
        outline: 'border-[#526c7a] bg-transparent text-[#e4edf1] hover:border-[#8ba6b4] hover:bg-[#1a2a33]',
        ghost: 'text-[#a8beca] hover:bg-[#1a2a33] hover:text-white',
        destructive: 'border-[#ff8a80]/50 bg-[#351c22] text-[#ffb1aa] hover:border-[#ff8a80] hover:bg-[#54252c]',
      },
      size: {
        default: 'min-h-9 px-3 py-2',
        sm: 'min-h-8 rounded-md px-2.5 text-xs',
        lg: 'min-h-11 px-5',
        icon: 'size-9',
      },
    },
    defaultVariants: { variant: 'default', size: 'default' },
  },
)

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement>, VariantProps<typeof buttonVariants> {}

const Button = forwardRef<HTMLButtonElement, ButtonProps>(({ className, variant, size, ...props }, ref) => (
  <button ref={ref} className={cn(buttonVariants({ variant, size }), className)} {...props} />
))
Button.displayName = 'Button'

export { Button, buttonVariants }
