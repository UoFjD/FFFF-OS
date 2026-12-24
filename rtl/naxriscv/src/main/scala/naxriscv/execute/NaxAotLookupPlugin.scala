// SPDX-License-Identifier: MIT
package naxriscv.execute

import naxriscv.DecodeList
import naxriscv.Global.XLEN
import naxriscv.frontend.DispatchPlugin
import naxriscv.interfaces.{RS1, RS2, SingleDecoding}
import naxriscv.misc.MmuPlugin
import naxriscv.riscv.IntRegFile
import spinal.core._
import spinal.lib.pipeline.Stageable

class NaxAotLookupPlugin(val euId: String = "EU0", val writebackAt: Int = 2)
    extends ExecutionUnitElementSimple(euId, staticLatency = false) {
  override def euWritebackAt = writebackAt

  private val FILL, FLUSH = Stageable(Bool())

  override val setup = create early new Setup {
    import SrcKeys._

    require(XLEN.get == 64)
    require(writebackAt >= 2)

    add(IntRegFile.TypeR(M"000000000000-----000-----0001011"), List(SRC1.RF))
    // Use the same read resources as a store, without SQ or a destination register.
    val fill = SingleDecoding(M"0000001----------001000000001011",
      List(IntRegFile -> RS1, IntRegFile -> RS2))
    val flush = IntRegFile.TypeNone(M"00000100000000000010000000001011")

    val dispatch = getService[DispatchPlugin]
    for ((op, select) <- Seq(fill -> FILL, flush -> FLUSH)) {
      eu.addMicroOp(op)
      eu.setCompletion(op, euCompletionAt)
      eu.setDecodingDefault(select, False)
      eu.addDecoding(op, DecodeList(select -> True))
      dispatch.fenceOlder(op)
      dispatch.fenceYounger(op)
    }
    findService[SrcPlugin](_.euId == euId).specify(fill, List(SRC1.RF, SRC2.RF))
  }

  override val logic = create late new Logic {
    val way0Mem = Mem(Bits(67 bits), 512).addAttribute("ram_style", "block")
    val way1Mem = Mem(Bits(67 bits), 512).addAttribute("ram_style", "block")
    val valid0, valid1, lru = Vec.fill(16)(Reg(Bits(32 bits)) init(0))
    val invalidate = Bool()
    val mmuFlush = getServiceOption[MmuPlugin].map { mmu =>
      mmu.setup.invalidatePort.cmd.valid || mmu.logic.invalidate.requested
    }.getOrElse(False)

    val read = new ExecuteArea(0) {
      import stage._

      val rs1 = SrcStageables.SRC1.asBits
      val rs2 = SrcStageables.SRC2.asBits
      val set = rs1(10 downto 2).asUInt
      val index = insert(set)
      val tag = insert(rs1(38 downto 11) ## rs1(1))
      val keyValid = insert(!rs1(63 downto 39).orR && !rs1(0))
      val valValid = insert(!rs2(63 downto 39).orR && !rs2(0) && rs2.orR)
      val hostPcIn = insert(rs2(38 downto 1))
      val readEnable = isFireing && !isFlushed && (SEL || FILL)
      val entry0 = way0Mem.readSync(set, enable = readEnable)
      val entry1 = way1Mem.readSync(set, enable = readEnable)

      // Read one bit from each bank alongside the synchronous tag RAM reads.
      // The next stage selects a bank, avoiding a 512:1 mux on the tag compare.
      def readMetadata(banks: Vec[Bits]): Bits = {
        val selected = Reg(Bits(16 bits)) init(0)
        when(readEnable) { selected := B(banks.map(_(set(4 downto 0)))) }
        when(invalidate) { selected := 0 }
        selected
      }
      val validBanks0 = readMetadata(valid0)
      val validBanks1 = readMetadata(valid1)
      val lruBanks = readMetadata(lru)
    }

    val access = new ExecuteArea(1) {
      import stage._

      val index = stage(read.index)
      val tag = stage(read.tag)
      val bank = index(8 downto 5)
      val hit0 = stage(read.keyValid) && read.validBanks0(bank) && read.entry0(66 downto 38) === tag
      val hit1 = stage(read.keyValid) && read.validBanks1(bank) && read.entry1(66 downto 38) === tag
      val lookupResult = insert(Mux(SEL && !mmuFlush && hit0,
        B(0, 25 bits) ## read.entry0(37 downto 0) ## B"0",
        Mux(SEL && !mmuFlush && hit1,
          B(0, 25 bits) ## read.entry1(37 downto 0) ## B"0", B(0, 64 bits))))

      // Latch fill/flush/LRU mutations into stage 2 to keep CommitPlugin flush
      // logic away from RAM write enables and metadata bank updates.
      // FILL and FLUSH carry fenceOlder + fenceYounger, so stage-2 commit has
      // zero RAW/WAW hazard with younger lookups.
      val fire = isFireing && !isFlushed
      val fillReq = insert(fire && FILL && !mmuFlush && stage(read.keyValid) && stage(read.valValid))
      val flushReq = insert(fire && FLUSH)
      val lruHitReq = insert(fire && SEL && !mmuFlush && (hit0 || hit1))
      val lruHitVal = insert(hit0)
      val fillWay = insert(Mux(hit0, False, Mux(hit1, True, read.lruBanks(bank))))
      val fillPayload = insert(tag ## stage(read.hostPcIn))
    }

    val commit = new ExecuteArea(2) {
      import stage._

      val index = stage(read.index)
      val doFill = stage(access.fillReq) && !mmuFlush
      val doFlush = mmuFlush || stage(access.flushReq)
      invalidate := doFlush
      val targetWay = stage(access.fillWay)
      val payload = stage(access.fillPayload)

      way0Mem.write(index, payload, enable = doFill && !targetWay)
      way1Mem.write(index, payload, enable = doFill && targetWay)

      val slot = index(4 downto 0)
      for (bank <- valid0.indices) {
        when(doFlush) {
          valid0(bank) := 0
          valid1(bank) := 0
          lru(bank) := 0
        } elsewhen(index(8 downto 5) === bank) {
          when(doFill) {
            when(targetWay) {
              valid1(bank)(slot) := True
            } otherwise {
              valid0(bank)(slot) := True
            }
            lru(bank)(slot) := !targetWay
          } elsewhen(stage(access.lruHitReq)) {
            lru(bank)(slot) := stage(access.lruHitVal)
          }
        }
      }
    }

    wb.payload := wbStage(access.lookupResult)
  }
}
