// SPDX-FileCopyrightText: 2023 "Everybody"
// SPDX-License-Identifier: MIT
// Adapted from pinned Vexii Bitmanip.scala (4e38f271), using Nax's native
// execution/formatting ownership and its older pinned Spinal primitives.
package naxriscv.execute

import naxriscv.Global.XLEN
import naxriscv.DecodeList
import naxriscv.interfaces._
import naxriscv.riscv.IntRegFile._
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline.Stageable

object NaxZbbPlugin extends AreaObject {
  val Mode = new SpinalEnum(binarySequential) {
    val ANDN, ORN, XNOR, CLZ, CTZ, CPOP, MINMAX, ROTATE, EXTEND, ORC, REV8 = newElement()
  }
  val MODE = Stageable(Mode())
  val WORD = Stageable(Bool())
  val LEFT = Stageable(Bool())
  val MIN = Stageable(Bool())
}

class NaxZbbPlugin(val euId: String, val withDeepOps: Boolean = true, val withMinMax: Boolean = true) extends ExecutionUnitElementSimple(euId, true) {
  import NaxZbbPlugin._
  override def euWritebackAt = 0
  override val setup = create early new Setup {
    import SrcKeys._
    require(XLEN.get == 64)
    if (withDeepOps) {
      eu.setDecodingDefault(WORD, False)
      eu.setDecodingDefault(LEFT, False)
    }
    if (withMinMax) {
      eu.setDecodingDefault(MIN, False)
    }
    for ((pattern, mode) <- Seq(
      (M"0100000----------111-----0110011", Mode.ANDN),
      (M"0100000----------110-----0110011", Mode.ORN),
      (M"0100000----------100-----0110011", Mode.XNOR))) {
      add(TypeR(pattern), List(SRC1.RF, SRC2.RF), DecodeList(MODE -> mode))
    }
    if (withMinMax) {
      for ((pattern, minimum, unsigned) <- Seq(
        (M"0000101----------100-----0110011", true, false),
        (M"0000101----------101-----0110011", true, true),
        (M"0000101----------110-----0110011", false, false),
        (M"0000101----------111-----0110011", false, true))) {
        add(TypeR(pattern), List(SRC1.RF, SRC2.RF, if(unsigned) Op.LESS_U else Op.LESS),
          DecodeList(MODE -> Mode.MINMAX, MIN -> Bool(minimum)))
      }
    }
    for ((pattern, mode) <- Seq(
      (M"001010000111-----101-----0010011", Mode.ORC),
      (M"011010111000-----101-----0010011", Mode.REV8),
      (M"000010000000-----100-----0111011", Mode.EXTEND))) {
      add(TypeI(pattern), List(SRC1.RF), DecodeList(MODE -> mode))
    }
    // The base Setup.signExtend helper hardcodes bit31; use the real formatter
    // API with explicit bit7/15 for these byte/halfword operations.
    for ((pattern, bit) <- Seq(
      (M"011000000100-----001-----0010011", 7),
      (M"011000000101-----001-----0010011", 15))) {
      val op = TypeI(pattern)
      add(op, List(SRC1.RF), DecodeList(MODE -> Mode.EXTEND))
      intFormat.signExtend(intFormatPort, op, bit)
    }
    if (withDeepOps) {
      for ((pattern, mode, word) <- Seq(
        (M"011000000000-----001-----0010011", Mode.CLZ, false),
        (M"011000000001-----001-----0010011", Mode.CTZ, false),
        (M"011000000010-----001-----0010011", Mode.CPOP, false),
        (M"011000000000-----001-----0011011", Mode.CLZ, true),
        (M"011000000001-----001-----0011011", Mode.CTZ, true),
        (M"011000000010-----001-----0011011", Mode.CPOP, true))) {
        add(TypeI(pattern), List(SRC1.RF), DecodeList(MODE -> mode, WORD -> Bool(word)))
      }
      for ((pattern, left, word, immediate) <- Seq(
        (M"0110000----------001-----0110011", true, false, false),
        (M"0110000----------101-----0110011", false, false, false),
        (M"011000-----------101-----0010011", false, false, true),
        (M"0110000----------001-----0111011", true, true, false),
        (M"0110000----------101-----0111011", false, true, false),
        (M"0110000----------101-----0011011", false, true, true))) {
        val op = if(immediate) TypeI(pattern) else TypeR(pattern)
        add(op, List(SRC1.RF, if(immediate) SRC2.I else SRC2.RF),
          DecodeList(MODE -> Mode.ROTATE, LEFT -> Bool(left), WORD -> Bool(word)))
        if(word) intFormat.signExtend(intFormatPort, op, 31)
      }
    }
  }

  override val logic = create late new Logic {
    val execute = new ExecuteArea(0) {
      import stage._
      val rs1 = SrcStageables.SRC1.asBits
      val rs2 = SrcStageables.SRC2.asBits
      val minmax = withMinMax generate Mux(SrcStageables.LESS ^ MIN, rs2, rs1)
      val reversedBytes, combinedBytes = Bits(64 bits)
      for(byte <- 0 until 8) {
        reversedBytes(byte*8,8 bits) := rs1((7-byte)*8,8 bits)
        combinedBytes(byte*8,8 bits) := (default -> rs1(byte*8,8 bits).orR)
      }
      if (withDeepOps) {
        // Vexii's shared64-bit rotate and half folding implement both widths.
        // Folding makes register W shifts naturally modulo32, including bit5.
        val input = Mux(WORD, rs1(31 downto 0).resize(64), rs1)
        val reversed = Mux(LEFT, input.reversed, input)
        val shifted = reversed.rotateRight(rs2(5 downto 0).asUInt)
        val patched = Mux(LEFT, shifted.reversed, shifted)
        val rotated = Bits(64 bits)
        rotated := patched
        when(WORD) { rotated(31 downto 0) := patched(31 downto 0) | patched(63 downto 32) }

        // Same pinned firstV2/OHToUInt primitives as Nax's native FPU.
        // For nonzero words, taking encoder low5 removes the leading high32
        // zeros. Explicit all-zero results keep the required32/64, not zero.
        val zeroInput = Mux(MODE === Mode.CTZ, input, input.reversed)
        val first = OHMasking.firstV2(zeroInput)
        val position = OHToUInt(first)
        val nonzeroCount = Mux(WORD, position(4 downto 0).resize(7), position.resize(7))
        val zeroCount = Mux(input.orR, nonzeroCount, Mux(WORD, U(32,7 bits), U(64,7 bits)))
        val population = CountOne(input)
        if (withMinMax) {
          wb.payload := MODE.mux(
            Mode.ANDN -> (rs1 & ~rs2), Mode.ORN -> (rs1 | ~rs2), Mode.XNOR -> (rs1 ^ ~rs2),
            Mode.CLZ -> zeroCount.asBits.resize(64), Mode.CTZ -> zeroCount.asBits.resize(64),
            Mode.CPOP -> population.asBits.resize(64), Mode.MINMAX -> minmax,
            Mode.ROTATE -> rotated, Mode.EXTEND -> rs1(15 downto 0).resize(64),
            Mode.ORC -> combinedBytes, Mode.REV8 -> reversedBytes)
        } else {
          wb.payload := MODE.mux(
            Mode.ANDN -> (rs1 & ~rs2), Mode.ORN -> (rs1 | ~rs2), Mode.XNOR -> (rs1 ^ ~rs2),
            Mode.CLZ -> zeroCount.asBits.resize(64), Mode.CTZ -> zeroCount.asBits.resize(64),
            Mode.CPOP -> population.asBits.resize(64),
            Mode.ROTATE -> rotated, Mode.EXTEND -> rs1(15 downto 0).resize(64),
            Mode.ORC -> combinedBytes, Mode.REV8 -> reversedBytes,
            default -> B(0, 64 bits))
        }
      } else if (withMinMax) {
        wb.payload := MODE.mux(
          Mode.ANDN -> (rs1 & ~rs2), Mode.ORN -> (rs1 | ~rs2), Mode.XNOR -> (rs1 ^ ~rs2),
          Mode.MINMAX -> minmax, Mode.EXTEND -> rs1(15 downto 0).resize(64),
          Mode.ORC -> combinedBytes, Mode.REV8 -> reversedBytes,
          default -> B(0, 64 bits))
      } else {
        wb.payload := MODE.mux(
          Mode.ANDN -> (rs1 & ~rs2), Mode.ORN -> (rs1 | ~rs2), Mode.XNOR -> (rs1 ^ ~rs2),
          Mode.EXTEND -> rs1(15 downto 0).resize(64),
          Mode.ORC -> combinedBytes, Mode.REV8 -> reversedBytes,
          default -> B(0, 64 bits))
      }
    }
  }
}

object NaxZbbSlowPlugin extends AreaObject {
  val Mode = new SpinalEnum(binarySequential) {
    val CLZ, CTZ, CPOP, ROTATE, MINMAX = newElement()
  }
  val MODE = Stageable(Mode())
  val WORD = Stageable(Bool())
  val LEFT = Stageable(Bool())
  val MIN  = Stageable(Bool())
  val UNSIGNED = Stageable(Bool())
}

// Pipelined 64-bit Zbb rotate, bit-scan/popcount, and optional min/max unit on EU0 (writebackAt=2)
// to keep deep 64-bit barrel rotators, priority encoders, and LESS->64b muxes off single-cycle ALU0/ALU1.
class NaxZbbSlowPlugin(val euId: String = "EU0", val writebackAt: Int = 2, val withMinMax: Boolean = false)
    extends ExecutionUnitElementSimple(euId, staticLatency = false) {
  import NaxZbbSlowPlugin._
  override def euWritebackAt = writebackAt
  override val setup = create early new Setup {
    import SrcKeys._
    require(XLEN.get == 64)
    require(writebackAt >= 2)
    eu.setDecodingDefault(WORD, False)
    eu.setDecodingDefault(LEFT, False)
    if (withMinMax) {
      eu.setDecodingDefault(MIN, False)
      eu.setDecodingDefault(UNSIGNED, False)
    }
    for ((pattern, mode, word) <- Seq(
      (M"011000000000-----001-----0010011", Mode.CLZ, false),
      (M"011000000001-----001-----0010011", Mode.CTZ, false),
      (M"011000000010-----001-----0010011", Mode.CPOP, false),
      (M"011000000000-----001-----0011011", Mode.CLZ, true),
      (M"011000000001-----001-----0011011", Mode.CTZ, true),
      (M"011000000010-----001-----0011011", Mode.CPOP, true))) {
      add(TypeI(pattern), List(SRC1.RF), DecodeList(MODE -> mode, WORD -> Bool(word)))
    }
    for ((pattern, left, word, immediate) <- Seq(
      (M"0110000----------001-----0110011", true, false, false),
      (M"0110000----------101-----0110011", false, false, false),
      (M"011000-----------101-----0010011", false, false, true),
      (M"0110000----------001-----0111011", true, true, false),
      (M"0110000----------101-----0111011", false, true, false),
      (M"0110000----------101-----0011011", false, true, true))) {
      val op = if(immediate) TypeI(pattern) else TypeR(pattern)
      add(op, List(SRC1.RF, if(immediate) SRC2.I else SRC2.RF),
        DecodeList(MODE -> Mode.ROTATE, LEFT -> Bool(left), WORD -> Bool(word)))
      if(word) intFormat.signExtend(intFormatPort, op, 31)
    }
    if (withMinMax) {
      for ((pattern, minimum, unsigned) <- Seq(
        (M"0000101----------100-----0110011", true, false),
        (M"0000101----------101-----0110011", true, true),
        (M"0000101----------110-----0110011", false, false),
        (M"0000101----------111-----0110011", false, true))) {
        add(TypeR(pattern), List(SRC1.RF, SRC2.RF),
          DecodeList(MODE -> Mode.MINMAX, MIN -> Bool(minimum), UNSIGNED -> Bool(unsigned)))
      }
    }
  }

  override val logic = create late new Logic {
    val s0 = new ExecuteArea(0) {
      import stage._
      val rs1 = SrcStageables.SRC1.asBits
      val rs2 = SrcStageables.SRC2.asBits
      val inputVal = Mux(WORD, rs1(31 downto 0).resize(64), rs1)
      val reversed = Mux(LEFT, inputVal.reversed, inputVal)
      val shamt = rs2(5 downto 0).asUInt
      val rotCoarseVal = shamt(5 downto 3).muxListDc(
        (0 until 8).map(i => i -> reversed.rotateRight(i * 8)))
      val zeroInputVal = Mux(MODE === Mode.CTZ, inputVal, inputVal.reversed)

      val input = insert(inputVal)
      val rotCoarse = insert(rotCoarseVal)
      val shamtLo = insert(shamt(2 downto 0))
      val zeroInput = insert(zeroInputVal)
      val minmaxOut = withMinMax generate {
        val less = Mux(UNSIGNED, rs1.asUInt < rs2.asUInt, rs1.asSInt < rs2.asSInt)
        insert(Mux(less ^ MIN, rs2, rs1))
      }
    }

    val s1 = new ExecuteArea(1) {
      import stage._
      val inputVal = stage(s0.input)
      val shifted = stage(s0.shamtLo).muxListDc(
        (0 until 8).map(i => i -> stage(s0.rotCoarse).rotateRight(i)))
      val patched = Mux(LEFT, shifted.reversed, shifted)
      val rotated = Bits(64 bits)
      rotated := patched
      when(WORD) { rotated(31 downto 0) := patched(31 downto 0) | patched(63 downto 32) }

      val first = OHMasking.firstV2(stage(s0.zeroInput))
      val position = OHToUInt(first)
      val nonzeroCount = Mux(WORD, position(4 downto 0).resize(7), position.resize(7))
      val zeroCount = Mux(inputVal.orR, nonzeroCount, Mux(WORD, U(32, 7 bits), U(64, 7 bits)))
      val population = CountOne(inputVal)

      val result = insert(if (withMinMax) {
        MODE.mux(
          Mode.CLZ -> zeroCount.asBits.resize(64),
          Mode.CTZ -> zeroCount.asBits.resize(64),
          Mode.CPOP -> population.asBits.resize(64),
          Mode.ROTATE -> rotated,
          Mode.MINMAX -> stage(s0.minmaxOut))
      } else {
        MODE.mux(
          Mode.CLZ -> zeroCount.asBits.resize(64),
          Mode.CTZ -> zeroCount.asBits.resize(64),
          Mode.CPOP -> population.asBits.resize(64),
          Mode.ROTATE -> rotated,
          default -> B(0, 64 bits))
      })
    }

    val wbArea = new ExecuteArea(writebackAt) {
      import stage._
      wb.payload := stage(s1.result)
    }
  }
}
