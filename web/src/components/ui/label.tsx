import { forwardRef } from 'react'
import type { LabelHTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

const Label = forwardRef<HTMLLabelElement, LabelHTMLAttributes<HTMLLabelElement>>(({ className, ...props }, ref) => (
  <label ref={ref} className={cn('ui-label text-sm font-medium text-[#e4edf1]', className)} {...props} />
))
Label.displayName = 'Label'
export { Label }
