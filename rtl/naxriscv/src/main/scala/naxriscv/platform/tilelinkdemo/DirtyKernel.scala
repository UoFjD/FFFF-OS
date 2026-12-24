package naxriscv.platform.tilelinkdemo
import spinal.core._
import spinal.core.sim._
import spinal.lib.bus.tilelink.sim.{MemoryAgent,Checker,TransactionA}
import spinal.lib.misc.Elf
import naxriscv.platform._
import java.io.{File,PrintWriter}
object DirtyKernel extends App {
 val root=args(0);val out=args(1);val stress=args.drop(2).contains("pressure");val native=args.drop(2).contains("native")
 val sc=SimConfig.allOptimisation.workspacePath(root+"/simWorkspace").workspaceName("DirtyKernel").withConfig(SpinalConfig(defaultConfigForClockDomains=ClockDomainConfig(resetKind=ASYNC)).includeSimulation)
 val c=sc.compile{val s=new SocDemo(1,withL2=true,xlen=64,withRvc=true,withFloat=true,withDouble=true);s.rework{spinal.core.fiber.Fiber build{DirtyMeasurements.expose(s)}};s}
 spinal.sim.SimManager.cpuAffinity=3
 c.doSimUntilVoid("kernel",seed=2){dut=>
  val cd=dut.clockDomain;var cycles=0L;var retired=0L
  cd.onSamplings{cycles+=1;if(cycles>20000000)simFailure("20M bounded kernel watchdog")};cd.forkStimulus(10)
  val ma=new MemoryAgent(dut.mem.node.bus,cd,seed=0,randomProberFactor=0.0f)(null){
   mem.randOffset=0x80000000L;driver.driver.noStall();override def delayOnA(a:TransactionA):Unit={cd.waitSampling(3)}
   val checker=if(monitor.bus.p.withBCE)Checker(monitor)
  }
  if(stress){ma.driver.driver.a.condition=()=>cycles%64>=32;if(ma.driver.driver.c!=null)ma.driver.driver.c.condition=()=>cycles%64>=32}
  val pa=new PeripheralEmulator(dut.peripheral.emulated.node.bus,dut.peripheral.custom.mei,dut.peripheral.custom.sei,cd)
  val elf=new Elf(new File(root+(if(native)"/../kernel-native.elf"else"/../kernel.elf")),64);elf.load(ma.mem,0x80000000L)
  val p=new NaxriscvTilelinkProbe(dut.naxes.head,0);val regs=Array.fill[Long](32)(0);val obs=new DirtyMeasurements(dut,cd,()=>cycles,out)
  val marker=elf.getSymbolAddress("marker");val finish=elf.getSymbolAddress("finish");var start=0L;var startRetired=0L;var tests=0
  val f=new PrintWriter(out+"/kernel.tsv");f.println("case\tcycles\tretired\tcheck")
  onSimEnd{f.flush();f.close()}
  p.architecturalCallbacks += {(ctx,rid)=>
   retired+=1;val ins=ma.mem.readInt(ctx.pc-0x80000000L);if(ctx.integerWriteValid){val rd=(ins>>>7)&31;if(rd!=0)regs(rd)=ctx.integerWriteData}
   if(ctx.pc==marker){val id=regs(10).toInt;val status=regs(11);assert(status==0,"Native selfcheck failed case="+id+" bad="+status)
    if(id<100){start=cycles;startRetired=retired;obs.dump("pre-"+id,true)}
    else if(id<200){obs.dump("case-"+(id-100),true);f.println(s"${id-100}\t${cycles-start}\t${retired-startRetired}\tPENDING");f.flush();println("KERNEL_TIMING case="+(id-100)+" cycles="+(cycles-start))}
    else{tests+=1;f.println(s"${id-200}\t0\t0\tPASS");f.flush()}
   }
   if(ctx.pc==finish){assert(regs(10)==0 && tests==(if(native) 3 else 5),"kernel incomplete");obs.dump("final");println(s"DIRTY_KERNEL_PASS tests=$tests cycles=$cycles retired=$retired pressure=$stress native=$native");simSuccess()}
  }
 }
}
