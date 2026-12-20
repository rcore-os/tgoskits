(require :asdf)

(let* ((directory (uiop:ensure-directory-pathname
                   (or (second sb-ext:*posix-argv*) (error "Expected a scratch directory"))))
       (source (merge-pathnames "double.lisp" directory)))
  (with-open-file (stream source :direction :output :if-exists :error)
    (write-line "(defun smoke-double (n) (+ n n))" stream))
  (multiple-value-bind (fasl warnings-p failure-p)
      (compile-file source :verbose nil :print nil)
    (declare (ignore warnings-p))
    (assert (not failure-p))
    (load fasl))
  (multiple-value-bind (output stderr status)
      (uiop:run-program '("/bin/sh" "-c" "printf '21\\n'; exit 7")
                        :output :string :ignore-error-status t)
    (declare (ignore stderr))
    (assert (eql 7 status))
    (let ((result (sb-thread:join-thread
                   (sb-thread:make-thread
                    (lambda () (funcall (symbol-function 'smoke-double) (parse-integer output)))))))
      (assert (eql 42 result)))))
