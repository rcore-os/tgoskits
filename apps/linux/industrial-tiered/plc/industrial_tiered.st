(* SPDX-License-Identifier: GPL-3.0-only *)
(* Fixed-point PID and safety interlock invoked by the C ABI bench_pid bridge. *)

FUNCTION_BLOCK PidController
  VAR_INPUT
    target : DINT;
    feedback : DINT;
    integral : DINT;
    prev_error : DINT;
    enable : BOOL;
    fault : BOOL;
  END_VAR
  VAR_OUTPUT
    output : DINT;
    next_integral : DINT;
    next_error : DINT;
  END_VAR
  VAR
    error : DINT;
    candidate : DINT;
    numerator : DINT;
  END_VAR

  IF (NOT enable) OR fault THEN
    output := 0;
    next_integral := 0;
    next_error := 0;
  ELSE
    error := target - feedback;
    next_error := error;

    candidate := integral + error;
    IF candidate > 4096 THEN
      next_integral := 4096;
    ELSIF candidate < -4096 THEN
      next_integral := -4096;
    ELSE
      next_integral := candidate;
    END_IF;

    numerator := 24 * error + 2 * next_integral + 8 * (error - prev_error);
    candidate := numerator / 16;
    IF candidate > 1024 THEN
      output := 1024;
    ELSIF candidate < -1024 THEN
      output := -1024;
    ELSE
      output := candidate;
    END_IF;
  END_IF;
END_FUNCTION_BLOCK

FUNCTION_BLOCK SafetyInterlock
  VAR_INPUT
    enable_request : BOOL;
    emergency_stop : BOOL;
    feedback_ok : BOOL;
    fault : BOOL;
    reset : BOOL;
  END_VAR
  VAR_OUTPUT
    permit : BOOL;
    trip_latched : BOOL;
  END_VAR

  IF emergency_stop OR (NOT feedback_ok) OR fault THEN
    trip_latched := TRUE;
  ELSIF reset AND (NOT emergency_stop) AND feedback_ok AND (NOT fault) THEN
    trip_latched := FALSE;
  END_IF;

  permit := enable_request AND (NOT trip_latched) AND (NOT emergency_stop)
            AND feedback_ok AND (NOT fault);
END_FUNCTION_BLOCK

PROGRAM IndustrialTiered
  (* bench_scan is injected into run() after STruCpp code generation. *)
END_PROGRAM

CONFIGURATION CONFIG0
  RESOURCE MainResource ON Linux
    TASK MainTask(INTERVAL := T#10ms, PRIORITY := 1);
    PROGRAM IndustrialProgram WITH MainTask : IndustrialTiered;
  END_RESOURCE
END_CONFIGURATION
