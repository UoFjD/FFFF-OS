// SPDX-FileCopyrightText: 2023 "Everybody"
//
// SPDX-License-Identifier: MIT

package naxriscv.execute.fpu

import naxriscv.utilities.MulSpliter
import spinal.core._
import spinal.lib._
import spinal.lib.pipeline._

class PipelinedMul(rsA : Stageable[UInt],
                   rsB : Stageable[UInt],
                   splitWidthA : Int,
                   splitWidthB : Int,
                   sum1WidthMax : Int,
                   sum2WidthMax : Int,
                   mulStage : Stage,
                   sum1Stage : Stage,
                   sum2Stage : Stage,
                   sum3Stage : Stage,
                   keepSlices : Boolean = true) extends Area{
  val splits = MulSpliter(widthOf(rsA), widthOf(rsB), splitWidthA, splitWidthB, false, false)
  val finalWidth = widthOf(rsA) + widthOf(rsB)
  val sum1Takes = splits.takeWhile(e => e.offsetC + e.widthC <= sum1WidthMax).size
  val sum2Takes = splits.takeWhile(e => e.offsetC + e.widthC <= sum2WidthMax).size-sum1Takes
  val sum3Takes = splits.size - sum1Takes - sum2Takes



  val keys = new AreaRoot{
    val MUL_SLICES1 = Stageable(Vec(splits.map(e => UInt(e.widthA + e.widthB bits))))
    val MUL_SLICES2  = Stageable(Vec(splits.drop(sum1Takes).map(e => UInt(e.widthA + e.widthB bits))))
    val MUL_SUM1 = Stageable(UInt(finalWidth bits))
    val MUL_SUM2 = Stageable(UInt(finalWidth bits))
    val MUL_SLICES3_REDUCED = Stageable(UInt(finalWidth bits))
    val MUL_RESULT = Stageable(UInt(finalWidth bits))
  }
  import keys._

  val mul = new Area{
    import mulStage._
    splits.foreach(e => MUL_SLICES1(e.id) := (rsA(e.offsetA, e.widthA bits) * rsB(e.offsetB, e.widthB bits)))
    if(keepSlices) {
      KeepAttribute(mulStage(rsA))
      KeepAttribute(mulStage(rsB))
    }
  }

  val sum1 = new Area {
    import sum1Stage._
    MUL_SUM1 := (if(sum1Takes != 0) splits.take(sum1Takes).map(e => (MUL_SLICES1(e.id) << e.offsetC).resize(finalWidth)).reduceBalancedTree(_ + _).resized else U(0))
    sum1Stage(MUL_SLICES2) := Vec(MUL_SLICES1.drop(sum1Takes))

    if(keepSlices) {
      KeepAttribute(sum1Stage(MUL_SLICES2))
    }
  }

  val sum2 = new Area {
    import sum2Stage._
    // For 2x2 Stratix V 27x27 splits (e.g. 53x53 mantissa -> 4 slices), the low and high
    // products do not overlap and can be concatenated directly, leaving one narrow mid-sum
    // plus one shortened upper-slice addition instead of a 4-way full-width adder tree.
    val fast2x2 = sum1Takes == 0 && sum3Takes == 0 && splits.size == 4 &&
      splits(0).offsetC == 0 &&
      splits(0).endC == splits(3).offsetC &&
      splits(3).endC == finalWidth &&
      splits(1).offsetC == splits(2).offsetC &&
      splits(1).widthC == splits(2).widthC

    if(fast2x2) {
      val s0 = MUL_SLICES2(0)
      val s1 = MUL_SLICES2(1)
      val s2 = MUL_SLICES2(2)
      val s3 = MUL_SLICES2(3)
      val midOff = splits(1).offsetC
      val midWidth = splits(1).widthC + 1
      val highLow = s3 @@ s0
      val midSum = s1.resize(midWidth) + s2.resize(midWidth)
      val hiSum = highLow(finalWidth - 1 downto midOff) + midSum.resize(finalWidth - midOff)
      MUL_SUM2 := hiSum @@ s0(midOff - 1 downto 0)
    } else {
      val sum2Terms = (if(sum1Takes != 0) Seq(sum2Stage(MUL_SUM1)) else Nil) ++
        splits.drop(sum1Takes).take(sum2Takes).map(e => (MUL_SLICES2(e.id - sum1Takes) << e.offsetC).resize(finalWidth))
      MUL_SUM2 := sum2Terms.reduceBalancedTree(_ + _)
    }

    if(sum3Takes != 0) {
      MUL_SLICES3_REDUCED := splits.drop(sum1Takes + sum2Takes).map(e => (MUL_SLICES2(e.id - sum1Takes) << e.offsetC).resize(finalWidth)).reduceBalancedTree(_ + _)
    }
  }

  val sum3 = new Area {
    import sum3Stage._
    MUL_RESULT := (if(sum3Takes != 0) MUL_SUM2 + MUL_SLICES3_REDUCED else sum3Stage(MUL_SUM2))
  }
}


